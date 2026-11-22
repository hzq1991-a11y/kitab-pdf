//! MuPDF behind [`kitab_ui::DocEngine`], so it can serve as the per-page fallback for PDFs
//! whose appearances hayro does not draw (decisions D11/D14).
//!
//! The engine itself is `kitab-mupdf`'s worker pool; this crate only adapts its API:
//! [`kitab_mupdf::DocId`] is opaque, so handles are mapped through a table, exactly like
//! the kitab app's own adapter does.

use kitab_core::{Bitmap, BookLayout, DocInfo, FindHit, FindOptions, Link, OpenError, RenderRequest, TextChar};
use kitab_mupdf::{DocId, Engine};
use kitab_ui::{DocEngine, DocHandle};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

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
        Self { inner: Engine::new(threads), next_handle: AtomicU64::new(1), ids: Mutex::new(HashMap::new()) }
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

    /// Render a page and return it as a `Bitmap`, for callers that only need pixels.
    pub fn render_page(&self, handle: DocHandle, request: RenderRequest) -> Result<Option<Bitmap>, String> {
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
        let handle = self.next_handle.fetch_add(1, Ordering::Relaxed);
        self.register(handle, doc);
        Ok((handle, info))
    }



    fn render(&self, doc: DocHandle, req: RenderRequest) -> Result<Option<Bitmap>, String> {
        self.render_page(doc, req)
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

    fn find_page(&self, doc: DocHandle, page: u32, query: &str, options: FindOptions) -> Vec<FindHit> {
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
        self.id(doc).and_then(|id| self.inner.page_plain_text(id, page).ok())
    }

    fn relayout(&self, doc: DocHandle, layout: BookLayout) -> Result<DocInfo, String> {
        let id = self.id(doc).ok_or_else(|| "document is closed".to_string())?;
        self.inner.relayout(id, layout)
    }

    fn extract_pages(
        &self,
        src: &Path,
        password: Option<&str>,
        pages: &[u32],
        out: &Path,
    ) -> Result<(), String> {
        let (doc, _info) = self.inner.open(src, password).map_err(|error| format!("{error:?}"))?;
        let result = self.inner.write_pdf(doc, pages.to_vec(), PathBuf::from(out));
        self.inner.close(doc);
        result.map(|_| ())
    }

    fn merge(&self, _inputs: &[(PathBuf, Option<String>)], _out: &Path) -> Result<u32, String> {
        Err("merge is not wired through this adapter yet".to_string())
    }

    fn shrink_caches(&self) {
        self.inner.shrink_caches(50);
    }

    fn form_fields(&self, doc: DocHandle, page: u32) -> Vec<kitab_core::FormField> {
        let Some(id) = self.id(doc) else { return Vec::new() };
        self.inner.form_fields(id, page).unwrap_or_default()
    }

    fn set_field(&self, doc: DocHandle, edit: kitab_core::FieldEdit) -> Result<Vec<u32>, String> {
        let id = self.id(doc).ok_or_else(|| "document is closed".to_string())?;
        self.inner.set_field(id, edit)
    }

    fn annotations(&self, doc: DocHandle) -> Vec<kitab_core::FileAnnot> {
        let Some(id) = self.id(doc) else { return Vec::new() };
        self.inner.annotations(id).unwrap_or_default()
    }

    fn close(&self, doc: DocHandle) {
        let Some(id) = self.ids.lock().ok().and_then(|mut ids| ids.remove(&doc)) else {
            return;
        };
        self.inner.close(id);
    }
}
