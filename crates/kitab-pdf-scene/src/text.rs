//! Text extraction and link annotations: what selection, search and link clicks need.
//!
//! The interpreter already walks every glyph run, so extraction is a second `Device` that
//! keeps the glyph boxes instead of drawing them. Coordinates come out of the interpreter
//! in page space with y pointing down (the same transform the renderer uses), which is
//! exactly the convention `TextChar`/`Link` expect.

use crate::SceneError;
use hayro::hayro_interpret::font::{Glyph, GlyphRun};
use hayro::hayro_interpret::util::{RectExt, TransformExt};
use hayro::hayro_interpret::{Context, Device, DrawMode, DrawProps, Image, ImageDrawProps, InterpreterCache, InterpreterSettings};
use hayro::hayro_syntax::object::{Array, Dict, Name, Object, Rect as PdfRect, String as PdfString};
use hayro::hayro_syntax::page::Page;
use hayro::hayro_syntax::Pdf;
use kurbo::Shape;
use std::collections::HashMap;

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
}

/// Extract every glyph of `page_index`, with lines assigned in reading order.
pub fn extract_text(pdf: &Pdf, page_index: usize) -> Result<Vec<GlyphChar>, SceneError> {
    let page = pdf.pages().get(page_index).ok_or(SceneError::PageOutOfRange {
        page: page_index,
        count: pdf.pages().len(),
    })?;
    let mut device = TextDevice::default();
    run_device(pdf, page, &mut device)?;
    let mut chars = device.chars;
    assign_lines(&mut chars);
    Ok(chars)
}

/// Collect the link annotations of `page_index`, resolving `/Dest` page references.
pub fn page_links(pdf: &Pdf, page_index: usize) -> Result<Vec<PageLink>, SceneError> {
    let page = pdf.pages().get(page_index).ok_or(SceneError::PageOutOfRange {
        page: page_index,
        count: pdf.pages().len(),
    })?;
    let page_index_of = page_index_map(pdf);
    let height = page.render_dimensions().1;
    let mut links = Vec::new();

    let Some(annots) = page.raw().get::<Array<'_>>(b"Annots") else {
        return Ok(links);
    };
    for annot in annots.iter::<Dict<'_>>() {
        if annot
            .get::<Name<'_>>(b"Subtype")
            .is_none_or(|subtype| subtype.as_str() != "Link")
        {
            continue;
        }
        let Some(rect) = annot.get::<PdfRect>(b"Rect") else { continue };
        let (x0, y0, x1, y1) = (rect.x0, rect.y0, rect.x1, rect.y1);
        let target = match action_target(&annot, &page_index_of) {
            Some(target) => target,
            None => continue,
        };
        let (left, right) = (x0.min(x1) as f32, x0.max(x1) as f32);
        let (bottom, top) = (y0.min(y1) as f32, y0.max(y1) as f32);
        links.push(PageLink {
            x: left,
            y: height - top,
            w: right - left,
            h: top - bottom,
            target,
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

fn action_target(annot: &Dict<'_>, page_index_of: &HashMap<u32, u32>) -> Option<LinkRef> {
    if let Some(action) = annot.get::<Dict<'_>>(b"A") {
        if let Some(uri) = action.get::<PdfString<'_>>(b"URI").map(|value| decode_pdf_string(value.as_bytes())) {
            return Some(LinkRef::Uri(uri));
        }
        if let Some(dest) = action.get::<Object<'_>>(b"D") {
            return dest_target(&dest, page_index_of);
        }
    }
    annot
        .get::<Object<'_>>(b"Dest")
        .and_then(|dest| dest_target(&dest, page_index_of))
}

fn dest_target(dest: &Object<'_>, page_index_of: &HashMap<u32, u32>) -> Option<LinkRef> {
    let array = dest.clone().into_array()?;
    let mut items = array.iter::<Object<'_>>();
    let first = items.next()?;
    let page = match &first {
        Object::Number(number) => page_index_of.get(&(number.as_i64() as u32)).copied(),
        Object::Dict(dict) => dict.obj_id().and_then(|id| page_index_of.get(&id.obj_number).copied()),
        _ => None,
    }?;
    // The next object is the destination kind; `/XYZ x y zoom` carries a y.
    let y = items.next().and_then(|kind| match kind {
        Object::Name(name) if name.as_str() == "XYZ" => {
            let _x = items.next();
            items.next().and_then(|value| match value {
                Object::Number(number) => Some(number.as_f32()),
                _ => None,
            })
        }
        _ => None,
    });
    Some(LinkRef::Page(page, y))
}

fn decode_pdf_string(bytes: &[u8]) -> String {
    // PDF strings are PDFDocEncoding or UTF-16BE with a BOM; URIs are practically ASCII.
    if bytes.starts_with(&[0xfe, 0xff]) {
        let units: Vec<u16> = bytes[2..]
            .chunks_exact(2)
            .map(|pair| u16::from_be_bytes([pair[0], pair[1]]))
            .collect();
        String::from_utf16_lossy(&units)
    } else {
        bytes.iter().map(|byte| char::from(*byte)).collect()
    }
}

fn run_device<'a>(_pdf: &'a Pdf, page: &Page<'a>, device: &mut impl Device<'a>) -> Result<(), SceneError> {
    let cache = InterpreterCache::new();
    let transform = page.initial_transform(true).to_kurbo();
    let crop_box = page.intersected_crop_box().to_kurbo();
    let mut state = Context::new(transform, crop_box, &cache, page.xref(), InterpreterSettings::default());
    hayro::hayro_interpret::interpret_page(page, &mut state, device);
    Ok(())
}

#[derive(Default)]
struct TextDevice {
    chars: Vec<GlyphChar>,
}

impl<'a> Device<'a> for TextDevice {
    fn draw_path(&mut self, _path: &kurbo::BezPath, _props: DrawProps<'a>, _draw_mode: &DrawMode) {}

    fn push_clip_path(&mut self, _clip_path: &hayro::hayro_interpret::ClipPath) {}

    fn push_transparency_group(
        &mut self,
        _opacity: f32,
        _mask: Option<hayro::hayro_interpret::SoftMask<'a>>,
        _blend_mode: hayro::hayro_interpret::BlendMode,
    ) {
    }

    fn draw_glyph_run(&mut self, run: &GlyphRun<'_, 'a>, props: DrawProps<'a>, _draw_mode: &DrawMode) {
        let mut previous: Option<kurbo::Rect> = None;
        for glyph in run.glyphs() {
            let matrix = props.transform * glyph.transform();
            let ch = glyph.as_unicode().and_then(first_char).unwrap_or(' ');
            // A space has no outline, so it has no box either: keep it as a zero-width
            // character at its origin, otherwise "Chapter 1" copies as "Chapter1".
            let rect = match glyph_box(glyph, matrix) {
                Some(rect) => rect,
                None if ch.is_whitespace() => {
                    // Spaces carry no box of their own; borrow the vertical extent of the
                    // glyph before them so line clustering keeps them on that line.
                    let origin = matrix * kurbo::Point::new(0.0, 0.0);
                    match previous {
                        Some(rect) => kurbo::Rect::new(origin.x, rect.y0, origin.x, rect.y1),
                        None => kurbo::Rect::new(origin.x, origin.y, origin.x, origin.y),
                    }
                }
                None => continue,
            };
            previous = Some(rect);
            self.chars.push(GlyphChar {
                ch,
                x: rect.x0 as f32,
                y: rect.y0 as f32,
                w: (rect.x1 - rect.x0) as f32,
                h: (rect.y1 - rect.y0) as f32,
                line: 0,
            });
        }
    }

    fn draw_image(&mut self, _image: Image<'a, '_>, _props: ImageDrawProps<'a>) {}

    fn pop_clip(&mut self) {}

    fn pop_transparency_group(&mut self) {}
}

fn glyph_box(glyph: &Glyph<'_>, matrix: kurbo::Affine) -> Option<kurbo::Rect> {
    let outline = match glyph {
        Glyph::Outline(outline) => outline.outline(),
        // Type 3 glyphs have their own procedurally built paths; the appearance pass in the
        // renderer handles those, and their text box is not worth inventing here.
        Glyph::Type3(_) => return None,
    };
    let bounds = outline.bounding_box();
    if !bounds.is_finite() || bounds.width() == 0.0 || bounds.height() == 0.0 {
        return None;
    }
    Some(matrix.transform_rect_bbox(bounds))
}

/// Assign reading-order line numbers by clustering glyph tops.
///
/// The tolerance adapts to the tallest glyph seen on the current line: a heading line has
/// tall glyphs and tolerates more vertical jitter than a line of small body text, which
/// keeps every glyph of one visual line on one index.
fn assign_lines(chars: &mut [GlyphChar]) {
    if chars.is_empty() {
        return;
    }
    let mut order: Vec<usize> = (0..chars.len()).collect();
    order.sort_by(|a, b| {
        let (a, b) = (&chars[*a], &chars[*b]);
        a.y.total_cmp(&b.y).then(a.x.total_cmp(&b.x))
    });
    let mut line = 0u32;
    let mut line_top = chars[order[0]].y;
    let mut line_height = chars[order[0]].h.max(2.0);
    for index in order {
        let glyph = &chars[index];
        let tolerance = (line_height * 0.6).max(2.0);
        if glyph.y - line_top > tolerance {
            line += 1;
            line_top = glyph.y;
            line_height = glyph.h.max(2.0);
        } else {
            line_height = line_height.max(glyph.h);
        }
        chars[index].line = line;
    }
}
/// The first character of a Unicode mapping, whatever shape the CMap produced.
fn first_char(text: hayro::hayro_interpret::hayro_cmap::BfString) -> Option<char> {
    match text {
        hayro::hayro_interpret::hayro_cmap::BfString::Char(ch) => Some(ch),
        hayro::hayro_interpret::hayro_cmap::BfString::String(string) => string.chars().next(),
    }
}
