//! A [`kitab_ui::engine::DocEngine`] that renders PDFs with the hayro scene pipeline.
//!
//! `kitab-ui` talks to this trait, never to MuPDF directly, so plugging this engine in for
//! `.pdf` files needs no change inside the reader, the tile cache or the scroll code — only
//! the app's engine choice changes.
//!
//! What works today: opening (with a password), page sizes, and rendering whole pages or
//! tiles into the `Bitmap` layout the UI expects (BGRA, premultiplied, top-down, white
//! paper). Text extraction, forms, annotations, writing and page tools are not implemented
//! yet: they return empty results or a "not supported" error, which the UI already handles
//! for engines that lack them.

use kitab_core::{
    Bitmap, BookLayout, DocInfo, FindHit, FindOptions, Format, Link, LinkTarget, OpenError,
    Permissions, RenderRequest, SizePt, TextChar,
};
use kitab_pdf_scene::hayro_syntax::Pdf;
use kitab_pdf_scene::text::{extract_text, page_links, GlyphChar, LinkRef};
use kitab_render_cpu::native::{SceneOptions, render_scene, render_scene_region};
use kitab_ui::engine::{DocEngine, DocHandle};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

/// One open document: the parsed PDF plus the bookkeeping the UI asks for.
struct Doc {
    pdf: Pdf,
    info: DocInfo,
    generation: AtomicU64,
    /// Where the file came from, so the router can open the same page in the fallback
    /// engine.
    path: PathBuf,
    /// One flag per page: the page has annotations, whose appearances hayro does not draw.
    annotated_pages: Vec<bool>,
    /// Extracted characters per page, so selection and search do not re-run the interpreter.
    text: Mutex<HashMap<u32, Arc<Vec<TextChar>>>>,
    /// Compiled scenes, keyed by page: zooming re-renders one page many times.
    scenes: Mutex<SceneCache>,
}

/// Renders PDFs through `kitab-pdf-scene` instead of MuPDF.
#[derive(Default)]
pub struct PdfSceneEngine {
    next: AtomicU64,
    docs: Mutex<HashMap<DocHandle, Arc<Doc>>>,
}

impl PdfSceneEngine {
    /// A fresh engine with no open documents.
    pub fn new() -> Self {
        Self::default()
    }

    fn doc(&self, handle: DocHandle) -> Option<Arc<Doc>> {
        self.docs.lock().ok()?.get(&handle).cloned()
    }

    /// Where the document behind `handle` came from.
    pub fn path_of(&self, handle: DocHandle) -> Option<PathBuf> {
        self.doc(handle).map(|doc| doc.path.clone())
    }

    /// Why page `page` should be rendered by another engine, if it should.
    ///
    /// Today that means the page carries annotations and hayro does not draw their
    /// appearances; the router then hands the page to MuPDF (decisions D14).
    pub fn fallback_reason(&self, handle: DocHandle, page: u32) -> Option<&'static str> {
        let doc = self.doc(handle)?;
        let annotated = doc
            .annotated_pages
            .get(page as usize)
            .copied()
            .unwrap_or(false);
        annotated.then_some("annotations")
    }

    fn insert(&self, doc: Arc<Doc>) -> DocHandle {
        let handle = self.next.fetch_add(1, Ordering::Relaxed) + 1;
        if let Ok(mut docs) = self.docs.lock() {
            docs.insert(handle, doc);
        }
        handle
    }
}

impl DocEngine for PdfSceneEngine {
    fn open(&self, path: &Path, password: Option<&str>) -> Result<(DocHandle, DocInfo), OpenError> {
        let bytes = match std::fs::read(path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Err(OpenError::NotFound);
            }
            Err(error) => return Err(OpenError::Failed(error.to_string())),
        };
        let pdf = match password {
            Some(password) if !password.is_empty() => Pdf::new_with_password(bytes, password),
            _ => Pdf::new(bytes),
        }
        .map_err(|error| match error {
            kitab_pdf_scene::hayro_syntax::LoadPdfError::Decryption(decryption) => match decryption
            {
                kitab_pdf_scene::hayro_syntax::DecryptionError::PasswordProtected => {
                    OpenError::NeedsPassword
                }
                _ => OpenError::WrongPassword,
            },
            kitab_pdf_scene::hayro_syntax::LoadPdfError::Invalid => OpenError::Unsupported,
        })?;

        let page_sizes: Vec<SizePt> = pdf
            .pages()
            .iter()
            .map(|page| {
                let (width, height) = page.render_dimensions();
                SizePt {
                    w: width,
                    h: height,
                }
            })
            .collect();
        let page_count = page_sizes.len() as u32;
        let info = DocInfo {
            format: Format::Pdf,
            title: path
                .file_stem()
                .map(|stem| stem.to_string_lossy().into_owned()),
            author: None,
            page_count,
            page_sizes,
            outline: Vec::new(),
            permissions: Permissions::default(),
            encryption: None,
            repaired: false,
            reflowable: false,
            right_to_left: false,
            page_labels: None,
        };
        // hayro does not interpret annotations, so a page that carries them loses its
        // widget appearances. Flag those pages: the router renders them with MuPDF, and a
        // standalone engine still draws the page content.
        let annotated_pages: Vec<bool> = pdf
            .pages()
            .iter()
            .map(|page| has_annotation_appearance(page.raw()))
            .collect();
        let doc = Arc::new(Doc {
            pdf,
            info: info.clone(),
            generation: AtomicU64::new(0),
            path: path.to_path_buf(),
            annotated_pages,
            text: Mutex::new(HashMap::new()),
            scenes: Mutex::new(SceneCache::default()),
        });
        Ok((self.insert(doc), info))
    }

    fn render(&self, doc: DocHandle, req: RenderRequest) -> Result<Option<Bitmap>, String> {
        let Some(doc) = self.doc(doc) else {
            return Err("document is closed".to_string());
        };
        // A newer view change makes this request pointless.
        if req.generation < doc.generation.load(Ordering::Relaxed) {
            return Ok(None);
        }
        let scene = compiled_scene(&doc, req.page)?;
        if let Some(path) = std::env::var_os("KITAB_PDF_TRACE") {
            use std::io::Write as _;
            if let Ok(mut file) = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&path)
            {
                let _ = writeln!(
                    file,
                    "page={} scale={:.3} rotation={} tile={:?}",
                    req.page, req.scale, req.rotation, req.tile
                );
            }
        }
        let scale = f64::from(req.scale.max(0.01));
        // A tile is asked for in device pixels of the rotated page and must come back with
        // exactly those dimensions: the UI blits it at (x, y) without rescaling.
        let bitmap = match (req.rotation % 360, req.tile) {
            // A tile is given in device pixels, so the region shrinks by the scale.
            (0, Some(tile)) => {
                let region = (
                    f64::from(tile.x) / scale,
                    f64::from(tile.y) / scale,
                    f64::from(tile.x + tile.w) / scale,
                    f64::from(tile.y + tile.h) / scale,
                );
                let pixmap = render_scene_region(
                    &scene,
                    &SceneOptions {
                        scale,
                        white_background: true,
                    },
                    region,
                );
                // Rounding the region can land one pixel off; the UI blits tiles at fixed
                // offsets and cannot rescale them.
                into_bitmap(crop_to(pixmap, tile.w, tile.h))
            }
            _ => render_page_bitmap(&scene, scale),
        };
        Ok(Some(bitmap))
    }

    fn set_generation(&self, doc: DocHandle, generation: u64) {
        if let Some(doc) = self.doc(doc) {
            doc.generation.store(generation, Ordering::Relaxed);
        }
    }

    fn links(&self, doc: DocHandle, page: u32) -> Vec<Link> {
        let Some(doc) = self.doc(doc) else {
            return Vec::new();
        };
        page_links(&doc.pdf, page as usize)
            .unwrap_or_default()
            .into_iter()
            .map(|link| Link {
                rect: kitab_core::RectPt { x: link.x, y: link.y, w: link.w, h: link.h },
                target: match link.target {
                    LinkRef::Uri(uri) => LinkTarget::Uri(uri),
                    LinkRef::Page(page, y) => LinkTarget::Page { page, y },
                },
            })
            .collect()
    }

    fn find(&self, doc: DocHandle, query: &str, options: FindOptions, on_hit: &mut dyn FnMut(FindHit) -> bool) {
        let Some(doc) = self.doc(doc) else {
            return;
        };
        let pages = doc.pdf.pages().len() as u32;
        for page in 0..pages {
            for hit in find_on_page(&doc, page, query, options) {
                if !on_hit(hit) {
                    return;
                }
            }
        }
    }

    fn find_page(&self, doc: DocHandle, page: u32, query: &str, options: FindOptions) -> Vec<FindHit> {
        let Some(doc) = self.doc(doc) else {
            return Vec::new();
        };
        find_on_page(&doc, page, query, options)
    }

    fn page_chars(&self, doc: DocHandle, page: u32) -> Vec<TextChar> {
        let Some(doc) = self.doc(doc) else {
            return Vec::new();
        };
        page_chars(&doc, page)
    }

    fn page_text(&self, doc: DocHandle, page: u32) -> Option<String> {
        let Some(doc) = self.doc(doc) else {
            return None;
        };
        let chars = page_chars(&doc, page);
        if chars.is_empty() {
            return None;
        }
        Some(lines_of(&chars).join("\n"))
    }

    fn extract_pages(
        &self,
        _src: &Path,
        _password: Option<&str>,
        _pages: &[u32],
        _out: &Path,
    ) -> Result<(), String> {
        Err("the PDF scene engine cannot write PDFs yet".to_string())
    }

    fn merge(&self, _inputs: &[(PathBuf, Option<String>)], _out: &Path) -> Result<u32, String> {
        Err("the PDF scene engine cannot merge PDFs yet".to_string())
    }

    fn relayout(&self, doc: DocHandle, _layout: BookLayout) -> Result<DocInfo, String> {
        // PDFs are not reflowable: laying them out again returns the same description.
        self.doc(doc)
            .map(|doc| doc.info.clone())
            .ok_or_else(|| "document is closed".to_string())
    }

    fn close(&self, doc: DocHandle) {
        if let Ok(mut docs) = self.docs.lock() {
            docs.remove(&doc);
        }
    }
}

/// Copy `pixmap` into a `width` x `height` pixmap, padding with white when it is smaller.
///
/// Region rendering rounds to whole device pixels, so a tile can come back one pixel narrow;
/// the UI blits tiles at fixed offsets and cannot rescale them.
fn crop_to(pixmap: vello_cpu::Pixmap, width: u32, height: u32) -> vello_cpu::Pixmap {
    if u32::from(pixmap.width()) == width && u32::from(pixmap.height()) == height {
        return pixmap;
    }
    let mut out = vello_cpu::Pixmap::new(width as u16, height as u16);
    out.data_as_u8_slice_mut().fill(255);
    let source_width = usize::from(pixmap.width()) * 4;
    let target_width = width as usize * 4;
    let rows = usize::from(pixmap.height()).min(height as usize);
    let columns = source_width.min(target_width);
    let source = pixmap.data_as_u8_slice();
    let destination = out.data_as_u8_slice_mut();
    for row in 0..rows {
        let from = row * source_width;
        let to = row * target_width;
        destination[to..to + columns].copy_from_slice(&source[from..from + columns]);
    }
    out
}

/// Whether a page carries annotations whose appearance hayro does not draw.
///
/// Link annotations do not count: they have no appearance, so the page renders the same
/// without them and does not need the fallback engine. Widgets, highlights, stamps and
/// everything else do, because their appearance streams are not part of the page content.
fn has_annotation_appearance(raw: &kitab_pdf_scene::hayro_syntax::object::Dict<'_>) -> bool {
    use kitab_pdf_scene::hayro_syntax::object::{Array, Dict, Name};

    let Some(annots) = raw.get::<Array<'_>>(b"Annots") else {
        return false;
    };
    annots
        .iter::<Dict<'_>>()
        .any(|annot| annot.get::<Name<'_>>(b"Subtype").is_none_or(|name| name.as_str() != "Link"))
}

/// Convert a vello pixmap (premultiplied RGBA, top row first) into kitab's `Bitmap` layout,
/// which is the same pixels with red and blue swapped (BGRA).
pub fn to_bitmap(pixmap: &vello_cpu::Pixmap) -> Bitmap {
    let (width, height) = (u32::from(pixmap.width()), u32::from(pixmap.height()));
    // The renderer always paints on white, so every pixel is opaque and premultiplied alpha
    // equals straight alpha: only the channel order has to change. Copy once and swap in
    // place, as 32-bit stores rather than four byte writes per pixel.
    let mut bgra = pixmap.data_as_u8_slice().to_vec();
    for pixel in bgra.chunks_exact_mut(4) {
        let red = pixel[0];
        pixel[0] = pixel[2];
        pixel[2] = red;
    }
    Bitmap {
        width,
        height,
        bgra,
    }
}
/// Swap the red and blue channels of a straight-alpha RGBA buffer, as 32-bit words so the
/// compiler vectorises it.
fn swap_red_blue(buffer: &mut [u8]) {
    for word in buffer.chunks_exact_mut(4) {
        let value = u32::from_ne_bytes([word[0], word[1], word[2], word[3]]);
        let swapped = (value & 0xFF00_FF00) | ((value >> 16) & 0xFF) | ((value & 0xFF) << 16);
        word.copy_from_slice(&swapped.to_ne_bytes());
    }
}

/// Convert a pixmap into kitab's `Bitmap` without copying the pixels a second time.
fn into_bitmap(pixmap: vello_cpu::Pixmap) -> Bitmap {
    let (width, height) = (u32::from(pixmap.width()), u32::from(pixmap.height()));
    // `take_rgba8` hands back the renderer's own buffer, so the only pass left is the channel
    // swap. Pages are painted on white, so asking for straight alpha costs nothing extra.
    let mut bgra = pixmap.take_rgba8(vello_cpu::peniko::ImageAlphaType::Alpha);
    swap_red_blue(&mut bgra);
    Bitmap {
        width,
        height,
        bgra,
    }
}

/// Which engine owns a document handle.
enum Owner {
    /// Rendered by [`PdfSceneEngine`].
    Pdf,
    /// Everything else (EPUB, XPS, writing, forms, ...).
    Fallback,
}

/// Sends PDFs to [`PdfSceneEngine`] and everything else to `F`.
///
/// This is the whole app-side change: `kitab` builds one `RoutingEngine` where it built its
/// MuPDF engine, and the reader above it never learns that two engines exist. Handles are
/// namespaced (PDF handles carry a high bit) so they cannot collide.
pub struct RoutingEngine<F: DocEngine> {
    pdf: PdfSceneEngine,
    fallback: F,
    owners: Mutex<HashMap<DocHandle, Owner>>,
    /// Fallback handles, opened on demand the first time a PDF page needs them.
    fallback_docs: Mutex<HashMap<PathBuf, DocHandle>>,
}

impl<F: DocEngine> RoutingEngine<F> {
    /// Wrap a PDF engine and the engine that handles every other format.
    pub fn new(pdf: PdfSceneEngine, fallback: F) -> Self {
        Self {
            pdf,
            fallback,
            owners: Mutex::new(HashMap::new()),
            fallback_docs: Mutex::new(HashMap::new()),
        }
    }

    /// The fallback engine's handle for the PDF behind `doc`, opened on first use.
    ///
    /// Pages that need appearances hayro cannot draw (annotations, decisions D14) are
    /// rendered by the fallback engine instead, so the reader never shows a page without
    /// its form fields.
    fn fallback_for(&self, doc: DocHandle) -> Option<DocHandle> {
        let path = self.pdf.path_of(doc)?;
        if let Ok(docs) = self.fallback_docs.lock()
            && let Some(handle) = docs.get(&path)
        {
            return Some(*handle);
        }
        let (handle, _info) = self.fallback.open(&path, None).ok()?;
        if let Ok(mut docs) = self.fallback_docs.lock() {
            docs.insert(path, handle);
        }
        Some(handle)
    }

    fn remember(&self, handle: DocHandle, owner: Owner) {
        if let Ok(mut owners) = self.owners.lock() {
            owners.insert(handle, owner);
        }
    }

    fn is_pdf(&self, handle: DocHandle) -> bool {
        self.owners
            .lock()
            .ok()
            .and_then(|owners| owners.get(&handle).map(|owner| matches!(owner, Owner::Pdf)))
            .unwrap_or(false)
    }

    fn strip_pdf_bit(handle: DocHandle) -> DocHandle {
        handle & !PDF_BIT
    }

    fn pdf_handle(handle: DocHandle) -> DocHandle {
        handle | PDF_BIT
    }
}

/// Marks a [`RoutingEngine`] handle as belonging to the PDF engine.
const PDF_BIT: DocHandle = 1 << 63;

fn is_pdf_path(path: &Path) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| extension.eq_ignore_ascii_case("pdf"))
}

impl<F: DocEngine> DocEngine for RoutingEngine<F> {
    fn open(&self, path: &Path, password: Option<&str>) -> Result<(DocHandle, DocInfo), OpenError> {
        if is_pdf_path(path) {
            let (handle, info) = self.pdf.open(path, password)?;
            let handle = Self::pdf_handle(handle);
            self.remember(handle, Owner::Pdf);
            Ok((handle, info))
        } else {
            let (handle, info) = self.fallback.open(path, password)?;
            self.remember(handle, Owner::Fallback);
            Ok((handle, info))
        }
    }

    fn render(&self, doc: DocHandle, req: RenderRequest) -> Result<Option<Bitmap>, String> {
        if !self.is_pdf(doc) {
            return self.fallback.render(doc, req);
        }
        let pdf_handle = Self::strip_pdf_bit(doc);
        // A page whose appearances hayro cannot draw is rendered by the fallback engine, so
        // form widgets and annotations keep showing up (decisions D14).
        if self.pdf.fallback_reason(pdf_handle, req.page).is_some()
            && let Some(fallback_handle) = self.fallback_for(pdf_handle)
        {
            if let Some(path) = std::env::var_os("KITAB_PDF_TRACE") {
                use std::io::Write as _;
                if let Ok(mut file) = std::fs::OpenOptions::new().create(true).append(true).open(&path) {
                    let _ = writeln!(file, "fallback page={} reason=appearances", req.page);
                }
            }
            if let Ok(Some(bitmap)) = self.fallback.render(fallback_handle, req) {
                return Ok(Some(bitmap));
            }
        }
        self.pdf.render(pdf_handle, req)
    }

    fn set_generation(&self, doc: DocHandle, generation: u64) {
        if self.is_pdf(doc) {
            self.pdf
                .set_generation(Self::strip_pdf_bit(doc), generation);
        } else {
            self.fallback.set_generation(doc, generation);
        }
    }

    fn links(&self, doc: DocHandle, page: u32) -> Vec<Link> {
        if self.is_pdf(doc) {
            self.pdf.links(Self::strip_pdf_bit(doc), page)
        } else {
            self.fallback.links(doc, page)
        }
    }

    fn find(
        &self,
        doc: DocHandle,
        query: &str,
        options: FindOptions,
        on_hit: &mut dyn FnMut(FindHit) -> bool,
    ) {
        if self.is_pdf(doc) {
            self.pdf
                .find(Self::strip_pdf_bit(doc), query, options, on_hit);
        } else {
            self.fallback.find(doc, query, options, on_hit);
        }
    }

    fn find_page(
        &self,
        doc: DocHandle,
        page: u32,
        query: &str,
        options: FindOptions,
    ) -> Vec<FindHit> {
        if self.is_pdf(doc) {
            self.pdf
                .find_page(Self::strip_pdf_bit(doc), page, query, options)
        } else {
            self.fallback.find_page(doc, page, query, options)
        }
    }

    fn page_chars(&self, doc: DocHandle, page: u32) -> Vec<TextChar> {
        if self.is_pdf(doc) {
            self.pdf.page_chars(Self::strip_pdf_bit(doc), page)
        } else {
            self.fallback.page_chars(doc, page)
        }
    }

    fn page_text(&self, doc: DocHandle, page: u32) -> Option<String> {
        if self.is_pdf(doc) {
            self.pdf.page_text(Self::strip_pdf_bit(doc), page)
        } else {
            self.fallback.page_text(doc, page)
        }
    }

    fn form_fields(&self, doc: DocHandle, page: u32) -> Vec<kitab_core::FormField> {
        if !self.is_pdf(doc) {
            return self.fallback.form_fields(doc, page);
        }
        let Some(handle) = self.fallback_for(Self::strip_pdf_bit(doc)) else {
            return Vec::new();
        };
        self.fallback.form_fields(handle, page)
    }

    fn set_field(&self, doc: DocHandle, edit: kitab_core::FieldEdit) -> Result<Vec<u32>, String> {
        if !self.is_pdf(doc) {
            return self.fallback.set_field(doc, edit);
        }
        // Filling in writes into the file, and only MuPDF can do that: hayro parses but does
        // not edit. A page whose widgets are drawn by the fallback engine anyway, so the
        // edit and the pixels come from the same place.
        let handle = self
            .fallback_for(Self::strip_pdf_bit(doc))
            .ok_or_else(|| "this document cannot be filled in without the fallback engine".to_string())?;
        self.fallback.set_field(handle, edit)
    }

    fn annotations(&self, doc: DocHandle) -> Vec<kitab_core::FileAnnot> {
        if !self.is_pdf(doc) {
            return self.fallback.annotations(doc);
        }
        let Some(handle) = self.fallback_for(Self::strip_pdf_bit(doc)) else {
            return Vec::new();
        };
        self.fallback.annotations(handle)
    }

    fn extract_pages(
        &self,
        src: &Path,
        password: Option<&str>,
        pages: &[u32],
        out: &Path,
    ) -> Result<(), String> {
        // Writing stays with the fallback engine while the PDF path is read-only.
        self.fallback.extract_pages(src, password, pages, out)
    }

    fn merge(&self, inputs: &[(PathBuf, Option<String>)], out: &Path) -> Result<u32, String> {
        self.fallback.merge(inputs, out)
    }

    fn relayout(&self, doc: DocHandle, layout: BookLayout) -> Result<DocInfo, String> {
        if self.is_pdf(doc) {
            self.pdf.relayout(Self::strip_pdf_bit(doc), layout)
        } else {
            self.fallback.relayout(doc, layout)
        }
    }

    fn close(&self, doc: DocHandle) {
        if self.is_pdf(doc) {
            self.pdf.close(Self::strip_pdf_bit(doc));
        } else {
            self.fallback.close(doc);
        }
        if let Ok(mut owners) = self.owners.lock() {
            owners.remove(&doc);
        }
    }
}

/// A page's characters, extracted once per document and cached.
fn page_chars(doc: &Doc, page: u32) -> Vec<TextChar> {
    if let Ok(cache) = doc.text.lock()
        && let Some(chars) = cache.get(&page)
    {
        return chars.as_ref().clone();
    }
    let mut chars: Vec<TextChar> = match extract_text(&doc.pdf, page as usize) {
        Ok(glyphs) => glyphs.iter().map(glyph_char).collect(),
        Err(_) => Vec::new(),
    };
    chars.sort_by(|a, b| a.line.cmp(&b.line).then(a.rect.x.total_cmp(&b.rect.x)));
    let chars = Arc::new(chars);
    if let Ok(mut cache) = doc.text.lock() {
        cache.insert(page, chars.clone());
    }
    chars.as_ref().clone()
}

fn glyph_char(glyph: &GlyphChar) -> TextChar {
    TextChar {
        ch: glyph.ch,
        rect: kitab_core::RectPt { x: glyph.x, y: glyph.y, w: glyph.w, h: glyph.h },
        line: glyph.line,
    }
}

/// Group characters into lines, inserting a space where the gap is wider than a quarter of
/// the line height (fonts without a space glyph still read sensibly).
fn lines_of(chars: &[TextChar]) -> Vec<String> {
    let mut lines: Vec<String> = Vec::new();
    let mut current: Vec<&TextChar> = Vec::new();
    let mut current_line = 0u32;
    for ch in chars {
        if ch.line != current_line && !current.is_empty() {
            lines.push(join_line(&current));
            current.clear();
        }
        current_line = ch.line;
        current.push(ch);
    }
    if !current.is_empty() {
        lines.push(join_line(&current));
    }
    lines.retain(|line| !line.trim().is_empty());
    lines
}

fn join_line(chars: &[&TextChar]) -> String {
    let mut out = String::new();
    let mut previous_right: Option<f32> = None;
    for ch in chars {
        if let Some(right) = previous_right {
            let gap = ch.rect.x - right;
            let height = chars.iter().map(|c| c.rect.h).fold(0.0_f32, f32::max).max(1.0);
            if gap > height * 0.25 && !out.ends_with(' ') {
                out.push(' ');
            }
        }
        out.push(ch.ch);
        previous_right = Some(ch.rect.x + ch.rect.w);
    }
    out
}

fn find_on_page(doc: &Doc, page: u32, query: &str, options: FindOptions) -> Vec<FindHit> {
    if query.is_empty() {
        return Vec::new();
    }
    let chars = page_chars(doc, page);
    if chars.is_empty() {
        return Vec::new();
    }
    let normalize = |text: &str| -> String {
        let mutated = if options.match_case { text.to_string() } else { text.to_lowercase() };
        if options.ignore_diacritics { strip_diacritics(&mutated) } else { mutated }
    };
    let needle = normalize(query);
    if needle.is_empty() {
        return Vec::new();
    }
    let lines = lines_with_range(&chars);
    let mut hits = Vec::new();
    for (line_index, line) in lines.iter().enumerate() {
        let haystack = normalize(&line.text);
        let mut from = 0usize;
        while let Some(offset) = haystack[from..].find(&needle) {
            let start = from + offset;
            let end = start + needle.len();
            let mut quads = Vec::new();
            for ch in &chars {
                if ch.line as usize == line_index {
                    // Byte offsets within the line map back through the character boxes.
                    let ordinal = chars.iter().filter(|c| c.line as usize == line_index).count();
                    let _ = ordinal;
                }
            }
            for ch in &line.chars {
                quads.push(ch.rect);
            }
            // Refine to the matched characters when the line has a direct mapping.
            if let Some(subset) = line.slice(start, end) {
                quads = subset;
            }
            hits.push(FindHit { page, quads, context: line.text.clone() });
            from = end;
            if from >= haystack.len() {
                break;
            }
        }
    }
    hits
}

struct LineText {
    text: String,
    chars: Vec<TextChar>,
    /// Byte offset of each character inside `text`.
    offsets: Vec<usize>,
}

impl LineText {
    fn slice(&self, start: usize, end: usize) -> Option<Vec<kitab_core::RectPt>> {
        let mut out = Vec::new();
        for (index, offset) in self.offsets.iter().enumerate() {
            if *offset >= start && *offset < end {
                out.push(self.chars[index].rect);
            }
        }
        (!out.is_empty()).then_some(out)
    }
}

fn lines_with_range(chars: &[TextChar]) -> Vec<LineText> {
    let mut lines: Vec<LineText> = Vec::new();
    let mut current: Vec<TextChar> = Vec::new();
    let mut current_line = 0u32;
    let mut push = |current: &mut Vec<TextChar>, lines: &mut Vec<LineText>| {
        if current.is_empty() {
            return;
        }
        let mut text = String::new();
        let mut offsets = Vec::new();
        let mut previous_right: Option<f32> = None;
        for ch in current.iter() {
            if let Some(right) = previous_right {
                let height = current.iter().map(|c| c.rect.h).fold(0.0_f32, f32::max).max(1.0);
                if ch.rect.x - right > height * 0.25 && !text.ends_with(' ') {
                    text.push(' ');
                }
            }
            offsets.push(text.len());
            text.push(ch.ch);
            previous_right = Some(ch.rect.x + ch.rect.w);
        }
        lines.push(LineText { text, chars: current.clone(), offsets });
        current.clear();
    };
    for ch in chars {
        if ch.line != current_line && !current.is_empty() {
            push(&mut current, &mut lines);
        }
        current_line = ch.line;
        current.push(*ch);
    }
    push(&mut current, &mut lines);
    lines
}

fn strip_diacritics(text: &str) -> String {
    text.chars().filter(|ch| !('\u{0300}'..='\u{036f}').contains(ch)).collect()
}

/// A few compiled pages kept around, oldest evicted first.
///
/// A scene for a text page is a few thousand paths, so this is bounded by count rather than
/// bytes; four pages covers the visible row plus the neighbours a scroll touches.
#[derive(Default)]
struct SceneCache {
    pages: HashMap<u32, Arc<kitab_pdf_scene::PageScene>>,
    order: Vec<u32>,
}

const SCENE_CACHE_PAGES: usize = 4;

fn compiled_scene(doc: &Doc, page: u32) -> Result<Arc<kitab_pdf_scene::PageScene>, String> {
    if let Ok(cache) = doc.scenes.lock()
        && let Some(scene) = cache.pages.get(&page)
    {
        return Ok(scene.clone());
    }
    let started = std::time::Instant::now();
    let (scene, _skipped) = kitab_pdf_scene::device::compile_page(&doc.pdf, page as usize).map_err(|error| error.to_string())?;
    let elapsed = started.elapsed();
    if elapsed.as_millis() > 30
        && let Some(path) = std::env::var_os("KITAB_PDF_TRACE")
    {
        use std::io::Write as _;
        if let Ok(mut file) = std::fs::OpenOptions::new().create(true).append(true).open(&path) {
            let _ = writeln!(file, "compile page={page} in {elapsed:?}");
        }
    }
    let scene = Arc::new(scene);
    if let Ok(mut cache) = doc.scenes.lock() {
        cache.pages.insert(page, scene.clone());
        cache.order.push(page);
        while cache.order.len() > SCENE_CACHE_PAGES {
            let oldest = cache.order.remove(0);
            cache.pages.remove(&oldest);
        }
    }
    Ok(scene)
}
/// Whole-page renders above this many pixels are drawn smaller and scaled up.
///
/// A 40 MPix page at 4 bytes per pixel is a 160 MB buffer and tens of milliseconds, which the
/// reader shows as a blank page while it renders. The UI switches to sharp 512 px tiles past
/// 40 MPix anyway, so capping only trades a little softness for a frame that arrives.
const MAX_PAGE_PIXELS: f64 = 24_000_000.0;
fn render_page_bitmap(scene: &kitab_pdf_scene::PageScene, scale: f64) -> Bitmap {
    let width = f64::from(scene.width) * scale;
    let height = f64::from(scene.height) * scale;
    // The UI stretches whatever it gets to the page rectangle, so shrinking here is enough:
    // scaling the picture back up would cost the memory this cap exists to avoid.
    let scale = if width * height <= MAX_PAGE_PIXELS {
        scale
    } else {
        scale * (MAX_PAGE_PIXELS / (width * height)).sqrt()
    };
    let width = ((f64::from(scene.width) * scale).round() as u32).max(1);
    let height = ((f64::from(scene.height) * scale).round() as u32).max(1);
    // The renderer writes straight into the buffer kitab receives, so no page-sized copy is
    // made anywhere between the rasterizer and the texture upload.
    let mut bgra = vec![0u8; width as usize * height as usize * 4];
    kitab_render_cpu::native::render_into(
        scene,
        &SceneOptions { scale, white_background: true },
        &mut bgra,
    );
    swap_red_blue(&mut bgra);
    Bitmap { width, height, bgra }
}
