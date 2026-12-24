//! MuPDF behind [`kitab_ui::DocEngine`], so it can serve as the per-page fallback for PDFs
//! whose appearances hayro does not draw (decisions D11/D14) — and as the engine that owns
//! every write: saving marks, page tools, signing, passwords, export and printing (D29).
//!
//! The engine itself is `kitab-mupdf`'s worker pool; this crate only adapts its API:
//! [`kitab_mupdf::DocId`] is opaque, so handles are mapped through a table. The writing
//! half is ported from kitab's own adapter (`crates/kitab/src/adapters.rs`), because the
//! router delegates every write to this engine: leaving it to the trait's defaults made
//! Save answer "this engine can't save marks".

use kitab_core::{
    Bitmap, BookLayout, DocInfo, FindHit, FindOptions, Link, OpenError, RenderRequest,
    SignatureCheck, TextChar,
};
use kitab_mupdf::{DocId, Engine};
use kitab_ui::engine::{ExportKind, Exported, PageOp, SignRequest, TrustedCert, Wanted};
use kitab_ui::{DocEngine, DocHandle};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

/// Where trusted signing certificates live (PRIVACY.md: in Kitab's data).
fn trust_dir() -> Option<PathBuf> {
    kitab_os::data_dir().map(|dir| dir.join("trusted-certs"))
}

/// MuPDF, as a document engine.
pub struct MupdfEngine {
    inner: Engine,
    next_handle: AtomicU64,
    /// Our handle to MuPDF's opaque `DocId`.
    ids: Mutex<HashMap<DocHandle, DocId>>,
}

impl MupdfEngine {
    /// A worker pool of `threads` workers (at least one).
    pub fn new(threads: usize) -> Self {
        Self {
            inner: Engine::new(threads),
            next_handle: AtomicU64::new(1),
            ids: Mutex::new(HashMap::new()),
        }
    }

    /// A pool sized from the machine's physical cores, like the app does.
    pub fn default_threads() -> Self {
        Self::new(Engine::default_threads())
    }

    fn id(&self, handle: DocHandle) -> Option<DocId> {
        self.ids.lock().ok()?.get(&handle).copied()
    }

    fn register(&self, handle: DocHandle, doc: DocId) {
        if let Ok(mut ids) = self.ids.lock() {
            ids.insert(handle, doc);
        }
    }

    fn handle_for(&self, doc: DocId) -> DocHandle {
        let handle = self.next_handle.fetch_add(1, Ordering::Relaxed);
        self.register(handle, doc);
        handle
    }

    /// Render a page and return it as a `Bitmap`, for callers that only need pixels.
    pub fn render_page(
        &self,
        handle: DocHandle,
        request: RenderRequest,
    ) -> Result<Option<Bitmap>, String> {
        let Some(doc) = self.id(handle) else {
            return Err("document is closed".to_string());
        };
        self.inner.render(doc, request)
    }

    /// How many documents MuPDF currently holds open.
    pub fn open_documents(&self) -> usize {
        self.inner.open_documents()
    }
}

impl DocEngine for MupdfEngine {
    fn open(&self, path: &Path, password: Option<&str>) -> Result<(DocHandle, DocInfo), OpenError> {
        let (doc, info) = self.inner.open(path, password)?;
        let handle = self.handle_for(doc);
        Ok((handle, info))
    }

    fn open_styled(
        &self,
        path: &Path,
        password: Option<&str>,
        style: kitab_core::BookStyle,
    ) -> Result<(DocHandle, DocInfo), OpenError> {
        let layout = BookLayout {
            style,
            ..BookLayout::DEFAULT
        };
        let (doc, info) = self.inner.open_with(path, password, layout)?;
        let handle = self.handle_for(doc);
        Ok((handle, info))
    }

    fn open_styled_released(
        &self,
        path: &Path,
        password: Option<&str>,
        style: kitab_core::BookStyle,
        release_file: bool,
    ) -> Result<(DocHandle, DocInfo), OpenError> {
        let layout = BookLayout {
            style,
            ..BookLayout::DEFAULT
        };
        let (doc, info) = if release_file {
            self.inner.open_released(path, password, layout)?
        } else {
            self.inner.open_with(path, password, layout)?
        };
        let handle = self.handle_for(doc);
        Ok((handle, info))
    }

    fn render(&self, doc: DocHandle, req: RenderRequest) -> Result<Option<Bitmap>, String> {
        self.render_page(doc, req)
    }

    fn render_when(
        &self,
        doc: DocHandle,
        req: RenderRequest,
        wanted: Wanted,
    ) -> Result<Option<Bitmap>, String> {
        let id = self
            .id(doc)
            .ok_or_else(|| "document is closed".to_string())?;
        self.inner.render_when(id, req, move || wanted())
    }

    fn render_shared_when(
        &self,
        doc: DocHandle,
        req: RenderRequest,
        wanted: Wanted,
    ) -> Result<Option<kitab_core::Rendered>, String> {
        // CPU bytes still take the shared-output entry point in the reader.
        // Keep its demand callback through the queue and the MuPDF abort cookie;
        // the trait default only checks at entry before calling plain render.
        self.render_when(doc, req, wanted)
            .map(|rendered| rendered.map(kitab_core::Rendered::Bytes))
    }

    fn render_print_when(
        &self,
        doc: DocHandle,
        req: RenderRequest,
        wanted: Wanted,
    ) -> Result<Option<Bitmap>, String> {
        let Some(id) = self.id(doc) else {
            return Ok(None);
        };
        self.inner.render_print_when(id, req, move || wanted())
    }

    fn export_print_pdf_when(
        &self,
        doc: DocHandle,
        plan: &kitab_print::layout::PrintPlan,
        grayscale: bool,
        out: &Path,
        wanted: Wanted,
    ) -> Result<bool, String> {
        if !wanted() {
            return Ok(false);
        }
        let Some(id) = self.id(doc) else {
            return Ok(false);
        };
        self.inner.export_print_pdf_when(
            id,
            plan.clone(),
            grayscale,
            out.to_path_buf(),
            move || wanted(),
        )
    }

    fn rendering(&self) -> bool {
        self.inner.rendering()
    }

    fn set_generation(&self, doc: DocHandle, generation: u64) {
        if let Some(id) = self.id(doc) {
            self.inner.set_generation(id, generation);
        }
    }

    fn links(&self, doc: DocHandle, page: u32) -> Vec<Link> {
        self.id(doc)
            .map(|id| self.inner.links(id, page).unwrap_or_default())
            .unwrap_or_default()
    }

    fn find(
        &self,
        doc: DocHandle,
        query: &str,
        options: FindOptions,
        on_hit: &mut dyn FnMut(FindHit) -> bool,
    ) {
        if let Some(id) = self.id(doc) {
            let _ = self.inner.find(id, query, options, |hit| on_hit(hit));
        }
    }

    fn find_page(
        &self,
        doc: DocHandle,
        page: u32,
        query: &str,
        options: FindOptions,
    ) -> Vec<FindHit> {
        self.id(doc)
            .and_then(|id| self.inner.find_page(id, page, query, options).ok())
            .unwrap_or_default()
    }

    fn page_chars(&self, doc: DocHandle, page: u32) -> Vec<TextChar> {
        self.id(doc)
            .and_then(|id| self.inner.page_chars(id, page).ok())
            .unwrap_or_default()
    }

    fn page_text(&self, doc: DocHandle, page: u32) -> Option<String> {
        self.id(doc)
            .and_then(|id| self.inner.page_plain_text(id, page).ok())
    }

    fn relayout(&self, doc: DocHandle, layout: BookLayout) -> Result<DocInfo, String> {
        let id = self
            .id(doc)
            .ok_or_else(|| "document is closed".to_string())?;
        self.inner.relayout(id, layout)
    }

    fn extract_pages(
        &self,
        src: &Path,
        password: Option<&str>,
        pages: &[u32],
        out: &Path,
    ) -> Result<(), String> {
        kitab_mupdf::tools::extract_pages(src, password, pages, out)
    }

    fn merge(&self, inputs: &[(PathBuf, Option<String>)], out: &Path) -> Result<u32, String> {
        kitab_mupdf::tools::merge(inputs, out)
    }

    fn shrink_caches(&self) {
        self.inner.shrink_caches(50);
    }

    fn form_fields(&self, doc: DocHandle, page: u32) -> Vec<kitab_core::FormField> {
        let Some(id) = self.id(doc) else {
            return Vec::new();
        };
        self.inner.form_fields(id, page).unwrap_or_default()
    }

    fn set_field(&self, doc: DocHandle, edit: kitab_core::FieldEdit) -> Result<Vec<u32>, String> {
        let id = self
            .id(doc)
            .ok_or_else(|| "document is closed".to_string())?;
        self.inner.set_field(id, edit)
    }

    fn annotations(&self, doc: DocHandle) -> Vec<kitab_core::FileAnnot> {
        let Some(id) = self.id(doc) else {
            return Vec::new();
        };
        self.inner.annotations(id).unwrap_or_default()
    }

    // ── writes ──────────────────────────────────────────────────────────

    fn write_marks(
        &self,
        src: &Path,
        password: Option<&str>,
        marks: &[kitab_core::Mark],
        edits: &[kitab_core::AnnotEdit],
        out: &Path,
    ) -> Result<usize, String> {
        kitab_mupdf::marks::write_marks(src, password, marks, edits, out)
    }

    fn write_pdf(&self, doc: DocHandle, pages: &[u32], out: &Path) -> Result<u32, String> {
        let id = self
            .id(doc)
            .ok_or_else(|| "document is closed".to_string())?;
        self.inner.write_pdf(id, pages.to_vec(), out.to_path_buf())
    }

    fn page_tool(
        &self,
        src: &Path,
        password: Option<&str>,
        op: &PageOp,
        out: &Path,
    ) -> Result<String, String> {
        use kitab_mupdf::pages as p;
        let count = |n: usize, one: &str, many: &str| {
            if n == 1 {
                format!("1 {one}")
            } else {
                format!("{n} {many}")
            }
        };
        Ok(match op {
            PageOp::Delete(pages) => {
                let left = p::delete_pages(src, password, pages, out)?;
                format!(
                    "Deleted {}; {} left",
                    count(pages.len(), "page", "pages"),
                    count(left as usize, "page", "pages")
                )
            }
            PageOp::Move(pages, before) => {
                p::move_pages(src, password, pages, *before, out)?;
                format!("Moved {}", count(pages.len(), "page", "pages"))
            }
            PageOp::Arrange(layout) => {
                let left = p::arrange(src, password, layout, out)?;
                format!("Saved {}", count(left as usize, "page", "pages"))
            }
            PageOp::Rotate(pages, degrees) => {
                p::rotate_pages(src, password, pages, *degrees, out)?;
                format!("Turned {}", count(pages.len(), "page", "pages"))
            }
            PageOp::Compress(shrink) => {
                use kitab_mupdf::compress::{Strength, compress_pdf};
                let strength = match shrink {
                    kitab_ui::Shrink::Lossless => Strength::Lossless,
                    kitab_ui::Shrink::Balanced => Strength::Balanced,
                    kitab_ui::Shrink::Smallest => Strength::Smallest,
                };
                let done = compress_pdf(src, password, strength, out)?;
                if done.after >= done.before {
                    // Nothing gained: don't leave a second, larger copy.
                    let _ = std::fs::remove_file(out);
                    return Err("This PDF is already as small as Kitab can make it.".into());
                }
                let percent = (done.after * 100)
                    .checked_div(done.before)
                    .map_or(0, |share| 100 - share.min(100));
                let pictures = match done.pictures {
                    0 => String::new(),
                    1 => ", 1 picture made smaller".into(),
                    n => format!(", {n} pictures made smaller"),
                };
                format!(
                    "{} → {} ({percent}% smaller{pictures})",
                    kitab_ui::reader::human_size(done.before),
                    kitab_ui::reader::human_size(done.after)
                )
            }
            PageOp::Number(first) => {
                let pages = p::number_pages(src, password, *first, out)?;
                format!("Numbered {}", count(pages as usize, "page", "pages"))
            }
            PageOp::Watermark(text) => {
                let pages = p::watermark(src, password, text, out)?;
                format!("Watermarked {}", count(pages as usize, "page", "pages"))
            }
            PageOp::Text => {
                let pages = p::extract_text(src, password, out)?;
                format!(
                    "Saved the text of {}",
                    count(pages as usize, "page", "pages")
                )
            }
            PageOp::Images => {
                let pictures = p::extract_images(src, password, out)?;
                if pictures == 0 {
                    return Err("this PDF has no pictures".into());
                }
                format!("Saved {}", count(pictures as usize, "picture", "pictures"))
            }
        })
    }

    fn set_password(
        &self,
        src: &Path,
        password: Option<&str>,
        new_password: Option<&str>,
        out: &Path,
    ) -> Result<(), String> {
        kitab_mupdf::tools::set_password(src, password, new_password, out)
    }

    fn images_to_pdf(&self, inputs: &[PathBuf], out: &Path) -> Result<u32, String> {
        kitab_mupdf::tools::images_to_pdf(inputs, out)
    }

    fn export_document(
        &self,
        src: &Path,
        password: Option<&str>,
        kind: ExportKind,
        out: &Path,
    ) -> Result<Exported, String> {
        export_document(src, password, kind, out)
    }

    fn signatures(
        &self,
        src: &Path,
        password: Option<&str>,
    ) -> Result<Vec<SignatureCheck>, String> {
        let fields = kitab_mupdf::sigs::signed_fields(src, password)?;
        if fields.is_empty() {
            return Ok(Vec::new());
        }
        let bytes = std::fs::read(src).map_err(|error| error.to_string())?;
        let trust = trust_dir()
            .map(|dir| kitab_sign::store::load(&dir))
            .unwrap_or_default();
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |done| done.as_secs());
        Ok(fields
            .iter()
            .map(|field| kitab_sign::verify(&bytes, field, &trust, now))
            .collect())
    }

    fn signer_of(&self, key_file: &Path, password: &str) -> Result<(String, String), String> {
        let bytes = std::fs::read(key_file).map_err(|error| error.to_string())?;
        let key = kitab_sign::sign::load_pfx(&bytes, password)?;
        Ok((key.name(), key.subject()))
    }

    fn sign_pdf(&self, src: &Path, req: &SignRequest, out: &Path) -> Result<(), String> {
        if out == src {
            return Err("choose a different file name than the original".into());
        }
        let bytes = std::fs::read(&req.key_file).map_err(|error| error.to_string())?;
        let key = kitab_sign::sign::load_pfx(&bytes, &req.password)?;
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |done| done.as_secs());
        let stamp = kitab_sign::format_unix(now);
        let digits: String = stamp.chars().filter(char::is_ascii_digit).collect();
        let taken = kitab_mupdf::sigs::signed_fields(src, None)
            .map(|fields| fields.len())
            .unwrap_or(0);
        let mut lines = vec![format!("Digitally signed by {}", key.name()), stamp];
        if let Some(reason) = &req.reason {
            lines.push(format!("Reason: {reason}"));
        }
        let new = kitab_mupdf::sigs::NewSignature {
            field: format!("Signature{}", taken + 1),
            page: req.page,
            rect: req.rect,
            lines,
            name: Some(key.name()),
            reason: req.reason.clone(),
            location: req.location.clone(),
            when: format!("D:{digits}00Z"),
        };
        let mut pdf = kitab_mupdf::sigs::prepare_signature(src, &new)?;
        kitab_sign::sign::fill(
            &mut pdf,
            kitab_mupdf::sigs::RANGE_MARK,
            kitab_mupdf::sigs::SIG_ROOM,
            &key,
            now,
        )?;
        let tmp = out.with_extension("pdf.kitab-tmp");
        std::fs::write(&tmp, &pdf).map_err(|error| format!("could not write: {error}"))?;
        std::fs::rename(&tmp, out).map_err(|error| {
            let _ = std::fs::remove_file(&tmp);
            format!("could not save: {error}")
        })
    }

    fn trusted_certs(&self) -> Vec<TrustedCert> {
        trust_dir()
            .map(|dir| kitab_sign::store::list(&dir))
            .unwrap_or_default()
            .into_iter()
            .map(|cert| TrustedCert {
                subject: cert.subject,
                fingerprint: cert.fingerprint,
                path: cert.path,
            })
            .collect()
    }

    fn trust_cert(&self, file: &Path) -> Result<Vec<String>, String> {
        let dir = trust_dir().ok_or("Kitab has no data folder")?;
        let bytes = std::fs::read(file).map_err(|error| error.to_string())?;
        kitab_sign::store::add(&dir, &bytes)
    }

    fn untrust_cert(&self, path: &Path) -> Result<(), String> {
        let dir = trust_dir().ok_or("Kitab has no data folder")?;
        kitab_sign::store::remove(&dir, path)
    }

    fn release_extra(&self, doc: DocHandle) {
        if let Some(id) = self.id(doc) {
            self.inner.release_helpers(id);
        }
    }

    fn close(&self, doc: DocHandle) {
        let Some(id) = self.ids.lock().ok().and_then(|mut ids| ids.remove(&doc)) else {
            return;
        };
        self.inner.close(id);
    }
}

/// Write the document at `src` as Markdown or text at `out`, with its pictures next to it.
///
/// Written to a temporary name and renamed, so a failure never leaves half a file.
fn export_document(
    src: &Path,
    password: Option<&str>,
    kind: ExportKind,
    out: &Path,
) -> Result<Exported, String> {
    use kitab_mupdf::export::{ImageOut, MarkdownOptions, to_markdown, to_text};
    if same_path(src, out) {
        return Err("choose a different file name than the original".into());
    }
    let is_markdown = src
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("md") || ext.eq_ignore_ascii_case("markdown"));
    let done = if is_markdown {
        // Markdown is already Markdown (and already text): a copy.
        let text = std::fs::read_to_string(src)
            .map_err(|error| format!("could not read the file: {error}"))?;
        kitab_mupdf::export::Exported {
            text,
            pages: 1,
            images: 0,
        }
    } else {
        match kind {
            ExportKind::Text => to_text(src, password, None)?,
            ExportKind::Markdown => {
                let stem = out
                    .file_stem()
                    .map(|stem| stem.to_string_lossy().into_owned())
                    .unwrap_or_else(|| "document".into());
                let folder = format!("{stem}_images");
                let dir = out.with_file_name(&folder);
                let options = MarkdownOptions {
                    pages: None,
                    images: Some(ImageOut {
                        dir: dir.clone(),
                        link_prefix: format!("{folder}/"),
                    }),
                    page_markers: false,
                };
                let done = to_markdown(src, password, &options)?;
                if done.images == 0 {
                    // Created for nothing (a text-only document).
                    let _ = std::fs::remove_dir(&dir);
                }
                done
            }
        }
    };
    let tmp = out.with_extension("kitab-tmp");
    std::fs::write(&tmp, done.text.as_bytes())
        .map_err(|error| format!("could not write the file: {error}"))?;
    std::fs::rename(&tmp, out).map_err(|error| {
        let _ = std::fs::remove_file(&tmp);
        format!("could not save the file: {error}")
    })?;
    Ok(Exported {
        pages: done.pages,
        images: done.images,
    })
}

/// Whether `a` and `b` are the same file (the export would replace its source).
fn same_path(a: &Path, b: &Path) -> bool {
    match (a.canonicalize(), b.canonicalize()) {
        (Ok(a), Ok(b)) => a == b,
        _ => a == b,
    }
}
