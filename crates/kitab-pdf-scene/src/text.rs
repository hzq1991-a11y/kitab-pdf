//! Text extraction and link annotations: what selection, search and link clicks need.
//!
//! The interpreter already walks every glyph run, so extraction is a second `Device` that
//! keeps the glyph boxes instead of drawing them. Coordinates come out of the interpreter
//! in page space with y pointing down (the same transform the renderer uses), which is
//! exactly the convention `TextChar`/`Link` expect.

use crate::SceneError;
use hayro::hayro_interpret::font::{Glyph, GlyphRun};
use hayro::hayro_interpret::util::{RectExt, TransformExt};
use hayro::hayro_interpret::{
    Context, Device, DrawMode, DrawProps, Image, ImageDrawProps, InterpreterCache,
};
use hayro::hayro_syntax::Pdf;
use hayro::hayro_syntax::object::{
    Array, Dict, MaybeRef, Name, Object, Rect as PdfRect, String as PdfString,
};
use hayro::hayro_syntax::page::Page;
use hayro_cmap::WritingMode;
use kurbo::Shape;
use std::cell::OnceCell;
use std::collections::{HashMap, HashSet};

/// One extracted glyph with its box in page points, y down.
#[derive(Debug, Clone, PartialEq)]
pub struct GlyphChar {
    /// The character the glyph maps to (space when the font gives no Unicode).
    pub ch: char,
    /// Left edge in page points.
    pub x: f32,
    /// Top edge in page points.
    pub y: f32,
    /// Width in page points.
    pub w: f32,
    /// Height in page points.
    pub h: f32,
    /// Reading-order line index.
    pub line: u32,
    /// The glyph advances vertically within its line/column.
    pub vertical: bool,
}

/// Where a link goes.
#[derive(Debug, Clone, PartialEq)]
pub enum LinkRef {
    /// A page (0-based) and an optional y in points.
    Page(u32, Option<f32>),
    /// An external URI.
    Uri(String),
}

/// A link annotation rectangle and its destination.
#[derive(Debug, Clone, PartialEq)]
pub struct PageLink {
    /// Left edge in page points.
    pub x: f32,
    /// Top edge in page points.
    pub y: f32,
    /// Width in page points.
    pub w: f32,
    /// Height in page points.
    pub h: f32,
    /// Where clicking it leads.
    pub target: LinkRef,
    /// Whether its destination can be a note. Known equation/section destinations
    /// still jump normally but must not turn a numeric link into a note popover.
    pub note_candidate: bool,
}

/// Extract every glyph of `page_index`, with lines assigned in reading order.
pub fn extract_text(pdf: &Pdf, page_index: usize) -> Result<Vec<GlyphChar>, SceneError> {
    extract(pdf, page_index, false)
}

/// Reading order with inferred word separators for selection, search and copying.
/// Raw extraction keeps stream order and the original glyph count for diagnostics.
pub fn reading_chars(pdf: &Pdf, page_index: usize) -> Result<Vec<GlyphChar>, SceneError> {
    extract(pdf, page_index, true)
}

fn extract(pdf: &Pdf, page_index: usize, reading: bool) -> Result<Vec<GlyphChar>, SceneError> {
    let page = pdf
        .pages()
        .get(page_index)
        .ok_or(SceneError::PageOutOfRange {
            page: page_index,
            count: pdf.pages().len(),
        })?;
    let mut device = TextDevice::default();
    run_device(pdf, page, &mut device)?;
    Ok(device.finish(reading))
}

/// Collect the link annotations of `page_index`, resolving `/Dest` page references.
pub fn page_links(pdf: &Pdf, page_index: usize) -> Result<Vec<PageLink>, SceneError> {
    let page = pdf
        .pages()
        .get(page_index)
        .ok_or(SceneError::PageOutOfRange {
            page: page_index,
            count: pdf.pages().len(),
        })?;
    let mut links = Vec::new();
    let Some(annots) = page.raw().get::<Array<'_>>(b"Annots") else {
        return Ok(links);
    };
    let resolver = DestinationResolver {
        pdf,
        page_index_of: page_index_map(pdf),
        named: OnceCell::new(),
    };
    let transform = page.initial_transform(true).to_kurbo();
    for annot in annots.raw_iter() {
        let Some(Object::Dict(annot)) = resolver.resolve(annot) else {
            continue;
        };
        if annot
            .get::<Name<'_>>(b"Subtype")
            .is_none_or(|subtype| subtype.as_str() != "Link")
        {
            continue;
        }
        let Some(rect) = annot.get::<PdfRect>(b"Rect") else {
            continue;
        };
        let Some((target, note_candidate)) = resolver.action_target(&annot) else {
            continue;
        };
        // Annotations and content must share crop offsets and intrinsic /Rotate.
        let rect = transform.transform_rect_bbox(rect.to_kurbo().abs());
        let values = [rect.x0, rect.y0, rect.width(), rect.height()].map(|v| v as f32);
        if values.iter().any(|value| !value.is_finite()) || values[2] <= 0.0 || values[3] <= 0.0 {
            continue;
        }
        links.push(PageLink {
            x: values[0],
            y: values[1],
            w: values[2],
            h: values[3],
            target,
            note_candidate,
        });
    }
    Ok(links)
}

/// Page object numbers to 0-based page indices.
pub fn page_index_map(pdf: &Pdf) -> HashMap<u32, u32> {
    let mut map = HashMap::new();
    for (index, page) in pdf.pages().iter().enumerate() {
        if let Some(id) = page.raw().obj_id() {
            map.insert(id.obj_number, index as u32);
        }
    }
    map
}

/// Resolves link destinations for one page. The name tree is indexed lazily on
/// the first named lookup, so URI and direct links pay nothing for it.
struct DestinationResolver<'a> {
    pdf: &'a Pdf,
    page_index_of: HashMap<u32, u32>,
    named: OnceCell<HashMap<Vec<u8>, Object<'a>>>,
}

impl<'a> DestinationResolver<'a> {
    fn resolve(&self, value: MaybeRef<Object<'a>>) -> Option<Object<'a>> {
        match value {
            MaybeRef::Ref(id) => self.pdf.xref().get(id.into()),
            MaybeRef::NotRef(value) => Some(value),
        }
    }

    fn named_destinations(&self) -> &HashMap<Vec<u8>, Object<'a>> {
        self.named.get_or_init(|| {
            let mut names = HashMap::new();
            let Some(root) = self.pdf.xref().get::<Dict<'_>>(self.pdf.xref().root_id()) else {
                return names;
            };
            if let Some(legacy) = root.get::<Dict<'_>>(b"Dests") {
                for key in legacy.keys() {
                    if let Some(value) = legacy.get::<Object<'_>>(key.as_ref()) {
                        names.insert(key.as_ref().to_vec(), value);
                    }
                }
            }
            let tree = root
                .get::<Dict<'_>>(b"Names")
                .and_then(|dict| dict.get::<Dict<'_>>(b"Dests"));
            let mut stack: Vec<_> = tree.into_iter().map(|node| (node, 0)).collect();
            let mut visited = HashSet::new();
            while let Some((node, depth)) = stack.pop() {
                // Indirect cycles and excessive direct nesting must not hang the UI.
                if depth >= 64 || node.obj_id().is_some_and(|id| !visited.insert(id)) {
                    continue;
                }
                if let Some(entries) = node.get::<Array<'_>>(b"Names") {
                    let mut entries = entries.raw_iter();
                    while let (Some(key), Some(value)) = (entries.next(), entries.next()) {
                        if let (Some(Object::String(key)), Some(value)) =
                            (self.resolve(key), self.resolve(value))
                        {
                            // Destination names are byte strings, not PDF text strings.
                            names.insert(key.as_bytes().to_vec(), value);
                        }
                    }
                }
                if let Some(kids) = node.get::<Array<'_>>(b"Kids") {
                    stack.extend(kids.raw_iter().filter_map(|kid| match self.resolve(kid) {
                        Some(Object::Dict(kid)) => Some((kid, depth + 1)),
                        _ => None,
                    }));
                }
            }
            names
        })
    }

    fn action_target(&self, annot: &Dict<'a>) -> Option<(LinkRef, bool)> {
        if let Some(action) = annot.get::<Dict<'_>>(b"A") {
            let target = match action.get::<Name<'_>>(b"S").as_deref() {
                Some(b"URI") => action
                    .get::<PdfString<'_>>(b"URI")
                    .map(|uri| (LinkRef::Uri(decode_pdf_string(uri.as_bytes())), false)),
                Some(b"GoTo") => action
                    .get::<Object<'_>>(b"D")
                    .and_then(|dest| self.dest_target(dest)),
                // In particular, a GoToR's page number belongs to a different file.
                _ => None,
            };
            if target.is_some() {
                return target;
            }
        }
        annot
            .get::<Object<'_>>(b"Dest")
            .and_then(|dest| self.dest_target(dest))
    }

    fn dest_target(&self, mut dest: Object<'a>) -> Option<(LinkRef, bool)> {
        let mut note_candidate = true;
        // Also bounds malformed dictionary/name aliases (including self-references).
        for _ in 0..32 {
            dest = match dest {
                Object::Name(name) => {
                    note_candidate &= named_note_candidate(name.as_ref());
                    self.named_destinations().get(name.as_ref())?.clone()
                }
                Object::String(name) => {
                    note_candidate &= named_note_candidate(name.as_bytes());
                    self.named_destinations().get(name.as_bytes())?.clone()
                }
                Object::Dict(dict) => dict.get::<Object<'_>>(b"D")?,
                Object::Array(array) => return Some((self.array_target(&array)?, note_candidate)),
                _ => return None,
            };
        }
        None
    }

    fn array_target(&self, array: &Array<'a>) -> Option<LinkRef> {
        let mut items = array.raw_iter();
        let page_index = match items.next()? {
            MaybeRef::Ref(id) => self.page_index_of.get(&id.obj_number).copied(),
            MaybeRef::NotRef(Object::Number(number)) => {
                // Be lenient about local zero-based page numbers, but never treat
                // a number as an object ID or truncate a fractional page number.
                let value = number.as_f64();
                (value >= 0.0 && value < self.pdf.pages().len() as f64 && value.fract() == 0.0)
                    .then_some(value as u32)
            }
            _ => None,
        }?;
        let page = self.pdf.pages().get(page_index as usize)?;
        let Object::Name(kind) = self.resolve(items.next()?)? else {
            return None;
        };
        // Keep null/unresolved positions: resolved iterators skip invalid references.
        let mut number = || match items.next().and_then(|value| self.resolve(value)) {
            Some(Object::Number(value)) if value.as_f64().is_finite() => Some(value.as_f64()),
            _ => None,
        };
        let y = match kind.as_ref() {
            b"XYZ" => {
                let x = number();
                destination_y(page, x, number())
            }
            b"FitH" | b"FitBH" => destination_y(page, None, number()),
            b"FitV" | b"FitBV" => destination_y(page, number(), None),
            b"FitR" => {
                let rect = kurbo::Rect::new(number()?, number()?, number()?, number()?).abs();
                Some(
                    page.initial_transform(true)
                        .to_kurbo()
                        .transform_rect_bbox(rect)
                        .y0 as f32,
                )
            }
            b"Fit" | b"FitB" => None,
            _ => return None,
        };
        let height = page.render_dimensions().1;
        Some(LinkRef::Page(
            page_index,
            y.filter(|value| value.is_finite())
                .map(|y| y.clamp(0.0, height)),
        ))
    }
}

/// Hyperref names identify equations and document structure before their text is
/// flattened into a generic page destination. Unknown names and direct arrays stay
/// candidates, so other PDF producers and ordinary footnotes keep working.
fn named_note_candidate(name: &[u8]) -> bool {
    let prefix = name
        .split(|byte| matches!(*byte, b'.' | b' '))
        .next()
        .unwrap_or(name);
    let prefix = prefix.strip_suffix(b"*").unwrap_or(prefix);
    ![
        b"equation".as_slice(),
        b"AMS",
        b"section",
        b"subsection",
        b"subsubsection",
        b"paragraph",
        b"subparagraph",
        b"chapter",
        b"part",
        b"appendix",
        b"figure",
        b"subfigure",
        b"table",
        b"subtable",
        b"page",
    ]
    .iter()
    .any(|known| prefix.eq_ignore_ascii_case(known))
}

/// LinkTarget represents vertical positioning only. Intrinsic 90/270 degree
/// rotation makes PDF x (rather than y) determine the displayed vertical axis.
fn destination_y(page: &Page<'_>, x: Option<f64>, y: Option<f64>) -> Option<f32> {
    let transform = page.initial_transform(true).to_kurbo();
    let [_, b, _, d, _, _] = transform.as_coeffs();
    if (b.abs() > f64::EPSILON && x.is_none()) || (d.abs() > f64::EPSILON && y.is_none()) {
        return None;
    }
    Some((transform * kurbo::Point::new(x.unwrap_or(0.0), y.unwrap_or(0.0))).y as f32)
}

fn decode_pdf_string(bytes: &[u8]) -> String {
    if bytes.starts_with(&[0xfe, 0xff]) {
        let units: Vec<u16> = bytes[2..]
            .chunks_exact(2)
            .map(|pair| u16::from_be_bytes([pair[0], pair[1]]))
            .collect();
        String::from_utf16_lossy(&units)
    } else if let Some(bytes) = bytes.strip_prefix(&[0xef, 0xbb, 0xbf]) {
        // PDF 2.0 also permits a UTF-8 BOM in a text string.
        String::from_utf8_lossy(bytes).into_owned()
    } else {
        // A PDF text string without a BOM uses PDFDocEncoding, not Latin-1.
        // In particular, ActualText may contain the fi/fl ligature or Euro here.
        bytes.iter().map(|byte| pdf_doc_char(*byte)).collect()
    }
}

fn pdf_doc_char(byte: u8) -> char {
    match byte {
        0x18 => '\u{02d8}',
        0x19 => '\u{02c7}',
        0x1a => '\u{02c6}',
        0x1b => '\u{02d9}',
        0x1c => '\u{02dd}',
        0x1d => '\u{02db}',
        0x1e => '\u{02da}',
        0x1f => '\u{02dc}',
        0x80 => '\u{2022}',
        0x81 => '\u{2020}',
        0x82 => '\u{2021}',
        0x83 => '\u{2026}',
        0x84 => '\u{2014}',
        0x85 => '\u{2013}',
        0x86 => '\u{0192}',
        0x87 => '\u{2044}',
        0x88 => '\u{2039}',
        0x89 => '\u{203a}',
        0x8a => '\u{2212}',
        0x8b => '\u{2030}',
        0x8c => '\u{201e}',
        0x8d => '\u{201c}',
        0x8e => '\u{201d}',
        0x8f => '\u{2018}',
        0x90 => '\u{2019}',
        0x91 => '\u{201a}',
        0x92 => '\u{2122}',
        0x93 => '\u{fb01}',
        0x94 => '\u{fb02}',
        0x95 => '\u{0141}',
        0x96 => '\u{0152}',
        0x97 => '\u{0160}',
        0x98 => '\u{0178}',
        0x99 => '\u{017d}',
        0x9a => '\u{0131}',
        0x9b => '\u{0142}',
        0x9c => '\u{0153}',
        0x9d => '\u{0161}',
        0x9e => '\u{017e}',
        0xa0 => '\u{20ac}',
        0x7f | 0x9f | 0xad => '\u{fffd}',
        _ => char::from(byte),
    }
}

fn run_device<'a>(
    pdf: &'a Pdf,
    page: &Page<'a>,
    device: &mut impl Device<'a>,
) -> Result<(), SceneError> {
    let cache = InterpreterCache::new_for_document(pdf.instance_id());
    let transform = page.initial_transform(true).to_kurbo();
    let crop_box = page.intersected_crop_box().to_kurbo();
    let mut state = Context::new(
        transform,
        crop_box,
        &cache,
        page.xref(),
        crate::fonts::interpreter_settings(),
    );
    hayro::hayro_interpret::interpret_page(page, &mut state, device);
    Ok(())
}

#[derive(Default)]
struct TextDevice {
    chars: Vec<PositionedChar>,
    marked_content: Vec<MarkedContent>,
}

#[derive(Clone, Copy)]
struct Metrics {
    baseline: f32,
    start: f32,
    end: f32,
    em: f32,
    vertical: bool,
}

struct PositionedChar {
    glyph: GlyphChar,
    metrics: Option<Metrics>,
}

struct MarkedContent {
    start: usize,
    actual_text: Option<String>,
    bounds: Option<kurbo::Rect>,
}

impl TextDevice {
    fn finish(mut self, reading: bool) -> Vec<GlyphChar> {
        // Retain replacement text even in a malformed stream missing its final EMC.
        while !self.marked_content.is_empty() {
            self.end_scope();
        }
        layout(self.chars, reading)
    }

    fn note_bounds(&mut self, bounds: kurbo::Rect) {
        if !bounds.is_finite() {
            return;
        }
        for scope in &mut self.marked_content {
            if scope.actual_text.is_some() {
                scope.bounds = Some(scope.bounds.map_or(bounds, |old| old.union(bounds)));
            }
        }
    }

    fn append_text(&mut self, text: &str, bounds: kurbo::Rect, metrics: Option<Metrics>) {
        // A Unicode sequence mapped from one glyph shares one geometry. Keep its
        // original order; assigning invented per-codepoint advances breaks clusters.
        self.chars.extend(text.chars().map(|ch| PositionedChar {
            metrics,
            glyph: GlyphChar {
                ch,
                x: bounds.x0 as f32,
                y: bounds.y0 as f32,
                w: bounds.width() as f32,
                h: bounds.height() as f32,
                line: 0,
                vertical: metrics.is_some_and(|m| m.vertical),
            },
        }));
    }

    fn end_scope(&mut self) {
        let Some(scope) = self.marked_content.pop() else {
            return;
        };
        let Some(actual_text) = scope.actual_text else {
            return;
        };
        let enclosed = &self.chars[scope.start..];
        let metrics = enclosed.first().and_then(|c| c.metrics).and_then(|first| {
            let last = enclosed.last()?.metrics?;
            ((first.baseline - last.baseline).abs() < first.em * 0.25).then_some(Metrics {
                end: last.end,
                ..first
            })
        });
        self.chars.truncate(scope.start);
        // An empty ActualText deliberately removes the enclosed text. A replacement
        // over vector outlines can have bounds despite there being no glyph callbacks.
        let bounds = scope.bounds.unwrap_or(kurbo::Rect::ZERO);
        self.append_text(&actual_text, bounds, metrics);
    }
}

impl<'a> Device<'a> for TextDevice {
    fn draw_path(&mut self, path: &kurbo::BezPath, props: DrawProps<'a>, draw_mode: &DrawMode) {
        if self
            .marked_content
            .iter()
            .any(|scope| scope.actual_text.is_some())
        {
            if let Some(bounds) = drawn_path_bounds(path, props.transform, draw_mode) {
                self.note_bounds(bounds);
            }
        }
    }

    fn push_clip_path(&mut self, _clip_path: &hayro::hayro_interpret::ClipPath) {}

    fn push_transparency_group(
        &mut self,
        _opacity: f32,
        _mask: Option<hayro::hayro_interpret::SoftMask<'a>>,
        _blend_mode: hayro::hayro_interpret::BlendMode,
    ) {
    }

    fn draw_glyph_run(
        &mut self,
        run: &GlyphRun<'_, 'a>,
        props: DrawProps<'a>,
        _draw_mode: &DrawMode,
    ) {
        // The interpreter marks the second paint pass of one logical run. Do
        // not deduplicate by coordinates: distinct overprinted Tj operations
        // may legitimately have identical glyphs and positions.
        if !run.is_text_extraction_pass() {
            return;
        }
        let glyphs = run.glyphs();
        // Device-space origins of the run. Text with no ink of its own (the
        // hidden OCR layers over scans, whose fonts carry positions but empty
        // glyph programs) still has its advances written into the content
        // stream, so the distance between neighbours is the character's width.
        let origins = glyphs
            .iter()
            .map(|glyph| (props.transform * glyph.transform()) * kurbo::Point::ORIGIN)
            .collect::<Vec<_>>();
        let vertical_writing = run.writing_mode() == WritingMode::Vertical;
        let mut previous: Option<kurbo::Rect> = None;
        for (index, glyph) in glyphs.iter().enumerate() {
            let matrix = props.transform * glyph.transform();
            let [a, b, c, d, x, y] = matrix.as_coeffs();
            // Some PDFs render upright columns by rotating a horizontal text
            // matrix 90 degrees instead of using a vertical CMap/WMode. The
            // text advance is the transformed x axis (a,b); when it points
            // mostly along page y, selection must use vertical hit geometry.
            let vertical = vertical_writing || b.abs() > a.abs() * 2.0;
            let text = glyph
                .as_unicode()
                .map(unicode_text)
                .unwrap_or_else(|| " ".into());
            if text.is_empty() {
                continue;
            }
            let rect = match glyph_box(glyph, matrix, &props.paint, 0) {
                Some(rect) => rect,
                // Empty outlines include spaces and logical characters such as
                // ZWJ: keep those at their origin so they copy and search but
                // take no room. A character that would show ink does get a box,
                // from its advance, when the font draws none (hidden OCR
                // layers).
                None => carries_ink(&text)
                    .then(|| advance_box(&origins, index, matrix, vertical))
                    .flatten()
                    .unwrap_or_else(|| {
                        let origin = matrix * kurbo::Point::ORIGIN;
                        match previous {
                            Some(rect) => kurbo::Rect::new(origin.x, rect.y0, origin.x, rect.y1),
                            None => kurbo::Rect::new(origin.x, origin.y, origin.x, origin.y),
                        }
                    }),
            };
            if !rect.is_finite() {
                continue;
            }
            previous = Some(rect);
            self.note_bounds(rect);
            let metrics = if !vertical && a > 0.0 && b.abs() < a * 0.05 && d.abs() > 0.0 {
                // Glyph outlines can be stretched to fit a PDF width. Undo that
                // stretch before applying the PDF advance in 1000-unit space.
                let width = match &**glyph {
                    Glyph::Outline(g) => g.advance_width().map(|w| f64::from(w) / g.pdf_stretch()),
                    Glyph::Type3(g) => g.advance_width().map(f64::from),
                };
                let end = width.map_or(rect.x1, |w| x + w * a);
                Some(Metrics {
                    baseline: y as f32,
                    start: x as f32,
                    end: end as f32,
                    em: (1000.0 * d.abs()) as f32,
                    vertical: false,
                })
            } else if vertical {
                vertical.then(|| Metrics {
                    baseline: x as f32,
                    start: y as f32,
                    end: y as f32 + rect.height() as f32,
                    em: (1000.0 * kurbo::Vec2::new(c, d).length()) as f32,
                    vertical: true,
                })
            } else {
                None
            };
            self.append_text(&text, rect, metrics);
        }
    }

    fn draw_image(&mut self, image: Image<'a, '_>, props: ImageDrawProps<'a>) {
        if self
            .marked_content
            .iter()
            .any(|scope| scope.actual_text.is_some())
        {
            self.note_bounds(image_bounds(&image, props.transform));
        }
    }

    fn pop_clip(&mut self) {}

    fn pop_transparency_group(&mut self) {}

    fn begin_marked_content(&mut self, _tag: &[u8], properties: Option<&Dict<'_>>) {
        let actual_text = properties
            .and_then(|properties| properties.get::<PdfString<'_>>(b"ActualText"))
            .map(|text| decode_pdf_string(text.as_bytes()));
        self.marked_content.push(MarkedContent {
            start: self.chars.len(),
            actual_text,
            bounds: None,
        });
    }

    fn end_marked_content(&mut self) {
        self.end_scope();
    }
}

/// Whether a character would normally paint something: letters and marks in a
/// script yes; spaces and the invisible separators (zero-width space, joiners,
/// soft hyphen, word joiner) no.
fn carries_ink(text: &str) -> bool {
    text.chars().any(|ch| {
        !ch.is_whitespace()
            && !matches!(ch, '\u{00ad}' | '\u{200b}'..='\u{200f}' | '\u{2060}'..='\u{2064}' | '\u{feff}')
    })
}

/// The box a glyph would occupy given only its position: the advance to its
/// neighbour out to the side, and a line's worth of em around the baseline.
///
/// Hidden OCR layers — the text laid invisibly over a scanned page — often use
/// fonts whose glyph programs are empty, so there is no ink to measure. Left
/// without a box, those characters copy and search but never show a selection.
/// The advances are still in the content stream, and the run's transform gives
/// the em, so a plausible box can be built where the ink would be.
fn advance_box(
    origins: &[kurbo::Point],
    index: usize,
    matrix: kurbo::Affine,
    vertical: bool,
) -> Option<kurbo::Rect> {
    let origin = *origins.get(index)?;
    if !origin.is_finite() {
        return None;
    }
    // The run's axes in page points. One axis unit is a thousandth of an em,
    // because hayro replays every glyph outline at an upem of 1000.
    let x_axis = matrix * kurbo::Point::new(1.0, 0.0) - origin;
    let y_axis = matrix * kurbo::Point::new(0.0, 1.0) - origin;
    // A text matrix may stretch one axis (OCR layers often do, to sit over a
    // scan), so the em is the larger of the two: the ink of a CJK character
    // would fill neither box exactly, and this keeps the highlight square.
    let em = 1000.0 * x_axis.length().max(y_axis.length());
    if !em.is_finite() || em <= 0.0 {
        return None;
    }
    // The advance reaches the next glyph of the run; the last glyph borrows the
    // one behind it. A lone glyph takes an em, which is right for the CJK OCR
    // layers this exists for, and overprinting duplicates keep their cell.
    let (advance, direction) = match origins.get(index + 1) {
        Some(next) => (origin.distance(*next), *next - origin),
        None => match index.checked_sub(1).and_then(|prior| origins.get(prior)) {
            Some(prior) => (prior.distance(origin), origin - *prior),
            None => (em, x_axis / x_axis.length().max(1e-9)),
        },
    };
    // A joiner or mark sharing its origin with the next glyph has no width of
    // its own; the character it joins carries the box.
    if !advance.is_finite() || advance <= 0.0 {
        return None;
    }
    let direction = direction / advance;
    // The transformed y axis carries the font's ascent sign (including the
    // PDF top-left flip), so preserve it instead of choosing an arbitrary
    // perpendicular sign.
    let across = y_axis / y_axis.length().max(1e-9);
    let start = origin;
    let end = origin + direction * advance;
    let (above, below) = if vertical {
        (0.5 * em, 0.5 * em)
    } else {
        (0.82 * em, 0.18 * em)
    };
    let corners = [
        start + across * above,
        end + across * above,
        start - across * below,
        end - across * below,
    ];
    let (mut x0, mut y0) = (f64::INFINITY, f64::INFINITY);
    let (mut x1, mut y1) = (f64::NEG_INFINITY, f64::NEG_INFINITY);
    for corner in corners {
        x0 = x0.min(corner.x);
        y0 = y0.min(corner.y);
        x1 = x1.max(corner.x);
        y1 = y1.max(corner.y);
    }
    let rect = kurbo::Rect::new(x0, y0, x1, y1);
    (rect.is_finite() && rect.width() > 0.0 && rect.height() > 0.0).then_some(rect)
}

fn glyph_box<'a>(
    glyph: &Glyph<'a>,
    matrix: kurbo::Affine,
    paint: &hayro::hayro_interpret::Paint<'a>,
    depth: u8,
) -> Option<kurbo::Rect> {
    match glyph {
        Glyph::Outline(outline) => {
            let bounds = outline.outline().bounding_box();
            if !bounds.is_finite() || bounds.width() == 0.0 || bounds.height() == 0.0 {
                return None;
            }
            Some(matrix.transform_rect_bbox(bounds))
        }
        Glyph::Type3(glyph) if depth < 16 => {
            // The interpreter normalizes d1's declared rectangle through the
            // actual FontMatrix. A declared ink box is independent of advance;
            // zero/negative advances must not remove a character from extraction.
            if let Some(bounds) = glyph.declared_bounds()
                && bounds.is_finite()
                && bounds.width() > 0.0
                && bounds.height() > 0.0
            {
                let bounds = matrix.transform_rect_bbox(bounds);
                if bounds.is_finite() && bounds.width() > 0.0 && bounds.height() > 0.0 {
                    return Some(bounds);
                }
            }
            // Colored d0 glyphs have no declared rectangle. Replaying into a
            // geometry-only device applies CharProc transforms without decoding
            // images or fabricating a 1000-unit em on the wrong side of a baseline.
            let mut device = GlyphBounds {
                bounds: None,
                depth: depth + 1,
            };
            glyph.interpret(&mut device, matrix, kurbo::Affine::IDENTITY, paint);
            device.bounds
        }
        Glyph::Type3(_) => None,
    }
}

fn image_bounds(image: &Image<'_, '_>, matrix: kurbo::Affine) -> kurbo::Rect {
    matrix.transform_rect_bbox(kurbo::Rect::new(
        0.0,
        0.0,
        f64::from(image.width()),
        f64::from(image.height()),
    ))
}

fn drawn_path_bounds(
    path: &kurbo::BezPath,
    matrix: kurbo::Affine,
    mode: &DrawMode,
) -> Option<kurbo::Rect> {
    if matches!(mode, DrawMode::Invisible) || path.elements().is_empty() {
        return None;
    }
    let mut bounds = path.bounding_box();
    if let DrawMode::Stroke(stroke) | DrawMode::FillAndStroke(_, stroke) = mode {
        // Bound in local space before applying the entire CTM: a nonuniform
        // transform scales stroke width too. Include caps and miter joins; clip
        // and dash gaps can only shrink the conservative selection rectangle.
        let radius =
            f64::from(stroke.line_width.abs()) * 0.5 * f64::from(stroke.miter_limit.max(1.0));
        bounds = bounds.inflate(radius, radius);
    }
    let bounds = matrix.transform_rect_bbox(bounds);
    bounds.is_finite().then_some(bounds)
}

struct GlyphBounds {
    bounds: Option<kurbo::Rect>,
    depth: u8,
}

impl GlyphBounds {
    fn include(&mut self, bounds: kurbo::Rect) {
        if bounds.is_finite() {
            self.bounds = Some(self.bounds.map_or(bounds, |old| old.union(bounds)));
        }
    }
}

impl<'a> Device<'a> for GlyphBounds {
    fn draw_path(&mut self, path: &kurbo::BezPath, props: DrawProps<'a>, mode: &DrawMode) {
        if let Some(bounds) = drawn_path_bounds(path, props.transform, mode) {
            self.include(bounds);
        }
    }

    fn push_clip_path(&mut self, _: &hayro::hayro_interpret::ClipPath) {}
    fn pop_clip(&mut self) {}
    fn push_transparency_group(
        &mut self,
        _: f32,
        _: Option<hayro::hayro_interpret::SoftMask<'a>>,
        _: hayro::hayro_interpret::BlendMode,
    ) {
    }
    fn pop_transparency_group(&mut self) {}

    fn draw_glyph_run(&mut self, run: &GlyphRun<'_, 'a>, props: DrawProps<'a>, mode: &DrawMode) {
        if matches!(mode, DrawMode::Invisible) {
            return;
        }
        for glyph in run.glyphs() {
            if let Some(bounds) = glyph_box(
                glyph,
                props.transform * glyph.transform(),
                &props.paint,
                self.depth,
            ) {
                self.include(bounds);
            }
        }
    }

    fn draw_image(&mut self, image: Image<'a, '_>, props: ImageDrawProps<'a>) {
        self.include(image_bounds(&image, props.transform));
    }
}

/// A dot and a capital have radically different ink tops on the same baseline.
/// Keep the original ink boxes for highlighting, and use pen positions for layout.
fn layout(mut chars: Vec<PositionedChar>, reading: bool) -> Vec<GlyphChar> {
    let baseline = |c: &PositionedChar| {
        c.metrics.map_or_else(
            || {
                if c.glyph.vertical {
                    c.glyph.x + c.glyph.w * 0.5
                } else {
                    c.glyph.y + c.glyph.h
                }
            },
            |m| m.baseline,
        )
    };
    let start = |c: &PositionedChar| {
        c.metrics.map_or_else(
            || {
                if c.glyph.vertical {
                    c.glyph.y
                } else {
                    c.glyph.x
                }
            },
            |m| m.start,
        )
    };
    let mut order: Vec<usize> = (0..chars.len()).collect();
    order.sort_by(|&a, &b| {
        let av = chars[a].glyph.vertical;
        let bv = chars[b].glyph.vertical;
        av.cmp(&bv).then_with(|| {
            if av {
                baseline(&chars[b]).total_cmp(&baseline(&chars[a]))
            } else {
                baseline(&chars[a]).total_cmp(&baseline(&chars[b]))
            }
        })
    });
    let mut line = 0u32;
    let mut anchor = None;
    for &index in &order {
        let c = &chars[index];
        let y = baseline(c);
        let em = c.metrics.map_or_else(
            || {
                if c.glyph.vertical {
                    c.glyph.w
                } else {
                    c.glyph.h
                }
            },
            |m| m.em,
        );
        let (base, size) = *anchor.get_or_insert((y, em));
        if (y - base).abs() > (size.min(em) * 0.25).max(0.75) {
            line += 1;
            anchor = Some((y, em));
        }
        chars[index].glyph.line = line;
    }
    if !reading {
        return chars.into_iter().map(|c| c.glyph).collect();
    }
    chars.sort_by(|a, b| {
        a.glyph
            .vertical
            .cmp(&b.glyph.vertical)
            .then_with(|| a.glyph.line.cmp(&b.glyph.line))
            .then_with(|| start(a).total_cmp(&start(b)))
    });
    let mut out: Vec<GlyphChar> = Vec::with_capacity(chars.len());
    let mut previous: Option<Metrics> = None;
    let mut breaks = 0;
    for mut c in chars {
        c.glyph.line += breaks;
        if let (Some(left), Some(right), Some(prev)) = (previous, c.metrics, out.last())
            && prev.line == c.glyph.line
            && !prev.vertical
            && !c.glyph.vertical
            && !prev.ch.is_whitespace()
            && !c.glyph.ch.is_whitespace()
            && left.end > left.start
            && right.start - left.end > 0.15 * left.em.min(right.em)
        {
            let em = left.em.min(right.em);
            let gap = right.start - left.end;
            // Never bridge a column gutter with a selectable space. Doing that
            // also hides the physical break from geometry-based note detection.
            if gap > 1.5 * em {
                breaks += 1;
                c.glyph.line += 1;
            } else {
                out.push(GlyphChar {
                    ch: ' ',
                    x: left.end,
                    y: left.baseline - 0.65 * em,
                    w: gap,
                    h: 0.65 * em,
                    line: prev.line,
                    vertical: false,
                });
            }
        }
        previous = c.metrics;
        out.push(c.glyph);
    }
    out
}
fn unicode_text(text: hayro::hayro_interpret::hayro_cmap::BfString) -> String {
    match text {
        hayro::hayro_interpret::hayro_cmap::BfString::Char(ch) => ch.to_string(),
        hayro::hayro_interpret::hayro_cmap::BfString::String(string) => string,
    }
}
