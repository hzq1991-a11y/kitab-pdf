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
    Permissions, RenderRequest, Rendered, SharedPage, SignatureCheck, SizePt, TextChar,
};
use kitab_pdf_scene::hayro_syntax::Pdf;
use kitab_pdf_scene::text::{GlyphChar, LinkRef, extract_text, page_links};
use kitab_render_cpu::native::{SceneOptions, render_scene_region};
use kitab_ui::engine::{
    DocEngine, DocHandle, ExportKind, Exported, PageOp, SignRequest, TrustedCert,
};
use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

/// One line into `$KITAB_PDF_TRACE`, when it is set.
///
/// The release app has no console (`windows_subsystem = "windows"`), so the GPU
/// path's milestones have to go to the trace file to be visible at all.
fn trace_gpu(line: &str) {
    let Some(path) = std::env::var_os("KITAB_PDF_TRACE") else {
        return;
    };
    use std::io::Write as _;
    if let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    {
        // Render threads write here too, so the whole line goes out in one
        // write: several format fragments would interleave.
        let elapsed = TRACE_START
            .get_or_init(std::time::Instant::now)
            .elapsed()
            .as_millis();
        let _ = file.write_all(format!("[{elapsed:>6} ms] {line}\n").as_bytes());
    }
}

/// When tracing started, so every line carries an orderable timestamp.
static TRACE_START: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();

/// Whether a page of ink on paper may come back as one channel of coverage.
///
/// On by default: it is a quarter of the video memory and the engine's probe
/// (`examples/mask8_probe.rs`) shows a bit-exact reconstruction on real pages.
/// `KITAB_PDF_NO_MASK=1` draws colour pages instead, for comparing.
fn mask_pages_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| {
        let enabled = std::env::var_os("KITAB_PDF_NO_MASK").is_none();
        if !enabled {
            trace_gpu("gpu: KITAB_PDF_NO_MASK is set, pages stay in colour");
        } else {
            trace_gpu("gpu: pages of ink on paper come back as one channel of coverage");
        }
        enabled
    })
}

/// Exact pixel identity. View generations cancel work; they do not change the
/// pixels and are deliberately excluded. DocHandle is never reused by an engine.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct GpuRenderKey {
    doc: DocHandle,
    page: u32,
    scale: u32,
    rotation: u16,
    tile: Option<kitab_core::TilePx>,
    /// Requested mono-mask mode and its contrast snapshot. Ink/paper follow
    /// immutably from doc/page; colour pages may conservatively miss on change.
    mask: Option<GpuMaskKey>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct GpuMaskKey {
    gamma: u32,
    gain: u32,
}

impl GpuMaskKey {
    fn new(gamma: f32, gain: f32) -> Self {
        Self {
            gamma: gamma.to_bits(),
            gain: gain.to_bits(),
        }
    }
}

impl GpuRenderKey {
    fn new(doc: DocHandle, req: &RenderRequest, mask: Option<GpuMaskKey>) -> Self {
        Self {
            doc,
            page: req.page,
            scale: req.scale.max(0.01).to_bits(),
            rotation: req.rotation % 360,
            tile: req.tile,
            mask,
        }
    }
}

#[derive(Clone, Copy)]
struct CachedGpuPage {
    image: kitab_render_gpu::PageImage,
    token: u64,
}

/// Metadata only: texture ownership and byte limits remain in GpuRenderer.
/// Bounding the index also bounds entries left behind by texture eviction.
#[derive(Default)]
struct GpuResultCache {
    entries: HashMap<GpuRenderKey, CachedGpuPage>,
    order: VecDeque<GpuRenderKey>,
}

impl GpuResultCache {
    const MAX_ENTRIES: usize = 256;

    fn remove(&mut self, key: &GpuRenderKey) {
        self.entries.remove(key);
        self.order.retain(|entry| entry != key);
    }

    fn touch(&mut self, key: GpuRenderKey) {
        self.order.retain(|entry| *entry != key);
        self.order.push_back(key);
    }

    fn insert(&mut self, key: GpuRenderKey, page: CachedGpuPage) {
        self.entries.insert(key, page);
        self.touch(key);
        while self.entries.len() > Self::MAX_ENTRIES {
            if let Some(oldest) = self.order.pop_front() {
                self.entries.remove(&oldest);
            } else {
                break;
            }
        }
    }

    fn remove_doc(&mut self, doc: DocHandle) {
        self.entries.retain(|key, _| key.doc != doc);
        self.order.retain(|key| key.doc != doc);
    }

    fn clear(&mut self) {
        self.entries.clear();
        self.order.clear();
    }
}

#[cfg(test)]
#[path = "gpu_cache_tests.rs"]
mod gpu_cache_tests;

#[cfg(test)]
mod rendering_tests;

/// The GPU renderer, opened once per engine.
///
/// Opening it costs ~0.7 s on this machine (a Direct3D 12 device plus vello's
/// pipelines, measured in decisions D20), which is two orders of magnitude more
/// than a page takes to draw. So it never happens on the thread that wants a
/// page: the engine warms it up on a background thread and the first pages of a
/// document are drawn by the CPU. `unavailable` latches the first failure: a
/// machine with no usable Direct3D 12 device renders every page on the CPU
/// instead of retrying the device on each one.
#[derive(Default)]
struct Gpu {
    renderer: Option<kitab_render_gpu::GpuRenderer>,
    results: GpuResultCache,
    cache_hits: u64,
    cache_disabled: bool,
    /// A background thread is opening the renderer right now.
    warming: bool,
    unavailable: bool,
    /// How many pages it has drawn, for the trace log and the tests.
    pages: u64,
    /// Pages it refused (soft mask, budget, device failure) and the CPU drew.
    fallbacks: u64,
    /// When the renderer last drew something. An idle one gives its page
    /// textures back after a while (and the device itself after a long while):
    /// those are the only ways to give the driver back what vello and wgpu keep
    /// in their pools, which never shrink on their own (M02632, D28).
    last_use: Option<std::time::Instant>,
    /// Pages drawn since the renderer last released its page textures.
    renders_since_release: u64,
}

impl Gpu {
    fn cached_page(&mut self, key: &GpuRenderKey) -> Option<kitab_render_gpu::PageImage> {
        let cached = self.results.entries.get(key).copied()?;
        if self
            .renderer
            .as_mut()
            .is_some_and(|renderer| renderer.touch_page(&cached.image, cached.token))
        {
            self.results.touch(*key);
            self.cache_hits += 1;
            self.last_use = Some(std::time::Instant::now());
            Some(cached.image)
        } else {
            self.results.remove(key);
            None
        }
    }

    fn release_textures(&mut self) -> u64 {
        self.results.clear();
        self.renders_since_release = 0;
        self.renderer
            .as_mut()
            .map_or(0, |renderer| renderer.release_textures())
    }
}

/// Open the renderer on a background thread, unless it is open or impossible.
///
/// The thread owns its own reference to the state, which is why the state sits
/// behind an `Arc`: the engine's `&self` cannot be handed to a thread.
fn warm_in_background(gpu: &Arc<Mutex<Gpu>>) {
    {
        let Ok(mut state) = gpu.lock() else {
            return;
        };
        if state.renderer.is_some() || state.unavailable || state.warming {
            return;
        }
        state.warming = true;
    }
    trace_gpu("gpu: opening the renderer in the background");
    let gpu_thread = Arc::clone(gpu);
    let spawned = std::thread::Builder::new()
        .name("kitab-gpu-warm".to_string())
        .spawn(move || {
            let started = std::time::Instant::now();
            let opened = kitab_render_gpu::GpuRenderer::new();
            let Ok(mut state) = gpu_thread.lock() else {
                return;
            };
            state.warming = false;
            match opened {
                Ok(renderer) => {
                    trace_gpu(&format!(
                        "gpu: {} opened in {} ms (background warm-up)",
                        renderer.adapter().name,
                        started.elapsed().as_millis()
                    ));
                    state.results.clear();
                    state.renderer = Some(renderer);
                    state.last_use = Some(std::time::Instant::now());
                    state.renders_since_release = 0;
                    drop(state);
                    spawn_reaper(&gpu_thread);
                }
                Err(error) => {
                    trace_gpu(&format!(
                        "gpu: no Direct3D 12 renderer, pages stay on the CPU ({error:#})"
                    ));
                    state.unavailable = true;
                }
            }
        });
    if spawned.is_err() {
        // No thread to spare: draw on the CPU and try again on the next page.
        if let Ok(mut state) = gpu.lock() {
            state.warming = false;
        }
    }
}

/// How long a renderer may sit idle before its page textures are given back,
/// from `KITAB_PDF_GPU_IDLE_S=<seconds>` (default 20 s).
fn idle_limit() -> std::time::Duration {
    std::time::Duration::from_secs(
        std::env::var("KITAB_PDF_GPU_IDLE_S")
            .ok()
            .and_then(|value| value.parse::<u64>().ok())
            .unwrap_or(20),
    )
}

/// How long an idle reader keeps the device and the pipelines, from
/// `KITAB_PDF_GPU_DROP_S=<seconds>` (default 30 s).
///
/// Releasing the page textures is cheap and happens after a short quiet (see
/// [`spawn_reaper`]); the device itself is only worth dropping once the reader
/// has really stopped, because it costs ~0.7 s to reopen and every lifecycle
/// leaks ~112 process handles inside wgpu's Direct3D 12 backend (D28 probe
/// `renderer_cycles`). Keeping it also keeps vello's high-water buffers, which
/// measured ~270 MB after a zoom sweep (D28) — so it does go, just not on every
/// pause.
fn drop_limit() -> std::time::Duration {
    std::time::Duration::from_secs(
        std::env::var("KITAB_PDF_GPU_DROP_S")
            .ok()
            .and_then(|value| value.parse::<u64>().ok())
            .unwrap_or(30),
    )
}

/// Give the page textures back once the renderer has been idle for a while, and
/// the whole renderer after a long while.
///
/// vello and wgpu keep their working buffers in pools that only grow, so the
/// process holds the high-water mark of every size it ever rendered (M02632:
/// ~750 MB after a zoom sweep while the page cache itself was 192 MB). The page
/// textures are what grows; the device and pipelines are a fixed 58 MB, so the
/// idle path releases the textures and keeps the device (D28). Dropping the
/// device is reserved for a long idle, because a lifecycle leaks handles.
fn spawn_reaper(gpu: &Arc<Mutex<Gpu>>) {
    // A page-turn run never leaves the renderer idle for `idle_limit()`, so
    // growth while flipping pages had no way down (M05009: 218 → 589 MB over
    // 21 pages, all of it held until the user stopped for 20 s). Releasing
    // after a short quiet once a burst has drawn a few pages bounds that.
    const QUIET: std::time::Duration = std::time::Duration::from_millis(1500);
    const QUIET_RENDERS: u64 = 6;
    let gpu_thread = Arc::clone(gpu);
    let spawned = std::thread::Builder::new()
        .name("kitab-gpu-reaper".to_string())
        .spawn(move || {
            let limit = idle_limit();
            let drop_after = drop_limit();
            loop {
                std::thread::sleep(std::time::Duration::from_millis(500));
                let Ok(mut state) = gpu_thread.lock() else {
                    return;
                };
                if state.renderer.is_none() {
                    return;
                }
                let idle = state
                    .last_use
                    .map_or(std::time::Duration::ZERO, |seen| seen.elapsed());
                if idle >= drop_after {
                    state.results.clear();
                    state.renderer = None;
                    state.renders_since_release = 0;
                    drop(state);
                    trace_gpu(&format!(
                        "gpu: let the renderer go after {:.0} s idle",
                        idle.as_secs_f32()
                    ));
                    return;
                }
                let churned = state.renders_since_release >= QUIET_RENDERS;
                // Nothing to give back once the last release emptied it; without this the
                // idle branch below fires every 500 ms for ever (D28, first cut).
                let held = state
                    .renderer
                    .as_ref()
                    .map_or(0, |renderer| renderer.texture_bytes());
                if held > 0 && (idle >= limit || (churned && idle >= QUIET)) {
                    let pages = state.renders_since_release;
                    let freed = state.release_textures();
                    drop(state);
                    trace_gpu(&format!(
                        "gpu: released {} MB of page textures after {} pages and {} ms quiet",
                        freed / (1024 * 1024),
                        pages,
                        idle.as_millis()
                    ));
                    continue;
                }
                drop(state);
            }
        });
    if spawned.is_err() {
        trace_gpu("gpu: no thread for the idle reaper");
    }
}

/// One open document: the parsed PDF plus the bookkeeping the UI asks for.
struct Doc {
    pdf: Pdf,
    info: DocInfo,
    generation: AtomicU64,
    closed: AtomicBool,
    /// Where the file came from, so the router can open the same page in the fallback
    /// engine.
    path: PathBuf,
    /// One flag per page: the page has annotations, whose appearances hayro does not draw.
    annotated_pages: Vec<bool>,
    /// Extracted characters per page, so selection and search do not re-run the interpreter.
    text: Mutex<HashMap<u32, Arc<Vec<TextChar>>>>,
    /// Compiled scenes, keyed by page: zooming re-renders one page many times.
    scenes: Mutex<SceneCache>,
    /// Per-item bounds, keyed by page: a tile needs them to drop the drawings
    /// that cannot reach it, and computing them for a 233k-item page costs one
    /// pass (M02632). Only filled for pages big enough to need it.
    tile_bounds: Mutex<HashMap<u32, Arc<Vec<Option<kitab_pdf_scene::kurbo::Rect>>>>>,
}

/// A synchronous render may wait for a scene, the CPU pool or the GPU lock.
/// Count it before those waits and balance every exit, including unwinding.
struct RenderInFlight<'a>(&'a AtomicU64);

impl<'a> RenderInFlight<'a> {
    fn new(counter: &'a AtomicU64) -> Self {
        counter.fetch_add(1, Ordering::Relaxed);
        Self(counter)
    }
}

impl Drop for RenderInFlight<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

/// Renders PDFs through `kitab-pdf-scene` instead of MuPDF.
#[derive(Default)]
pub struct PdfSceneEngine {
    next: AtomicU64,
    docs: Mutex<HashMap<DocHandle, Arc<Doc>>>,
    gpu: Arc<Mutex<Gpu>>,
    rendering: AtomicU64,
}

impl PdfSceneEngine {
    /// A fresh engine with no open documents.
    pub fn new() -> Self {
        Self::default()
    }

    /// Start opening the renderer on a background thread.
    ///
    /// Call it when the app starts, not when a page arrives: a document opened
    /// even a second later then has a renderer already (decisions D20).
    pub fn warm_gpu_in_background(&self) {
        warm_in_background(&self.gpu);
    }

    /// Open the Direct3D 12 renderer now, on the calling thread.
    ///
    /// The app never calls this: it would put ~0.7 s in front of a page (see
    /// [`warm_in_background`], which it uses instead). Tests call it so that
    /// their very first request is already served by the GPU.
    pub fn warm_gpu(&self) {
        {
            let Ok(state) = self.gpu.lock() else {
                return;
            };
            if state.renderer.is_some() || state.unavailable {
                return;
            }
        }
        let started = std::time::Instant::now();
        let opened = kitab_render_gpu::GpuRenderer::new();
        let Ok(mut state) = self.gpu.lock() else {
            return;
        };
        match opened {
            Ok(renderer) => {
                trace_gpu(&format!(
                    "gpu: {} opened in {} ms",
                    renderer.adapter().name,
                    started.elapsed().as_millis()
                ));
                state.results.clear();
                state.renderer = Some(renderer);
            }
            Err(error) => {
                trace_gpu(&format!(
                    "gpu: no Direct3D 12 renderer, pages stay on the CPU ({error:#})"
                ));
                state.unavailable = true;
            }
        }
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

    /// CPU drawing shared by the byte entry point and the GPU fallback. The caller
    /// owns the in-flight guard, so one request is counted once across both paths.
    fn render_bitmap(&self, doc: DocHandle, req: RenderRequest) -> Result<Option<Bitmap>, String> {
        let Some(doc) = self.doc(doc) else {
            return Err("document is closed".to_string());
        };
        // A newer view change makes this request pointless.
        if req.generation < doc.generation.load(Ordering::Relaxed) {
            return Ok(None);
        }
        let scene = compiled_scene(&doc, req.page)?;
        trace_gpu(&format!(
            "cpu: page={} scale={:.3} rotation={} tile={:?}",
            req.page, req.scale, req.rotation, req.tile
        ));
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

    /// Draw `req` on the GPU into a shared texture (decisions D20).
    ///
    /// `None` means "draw this on the CPU": no Direct3D 12 device, a soft mask
    /// the GPU cannot express yet (G4), a rotation this path does not apply, or a
    /// page over the pixel budget. The caller then calls [`Self::render`], which
    /// is byte-for-byte the old path.
    fn render_on_gpu(&self, doc: DocHandle, req: &RenderRequest) -> Option<SharedPage> {
        // A switch for reproducing what a machine without a usable Direct3D 12
        // device sees (every page on the CPU, so a slow page stays slow): set
        // `KITAB_PDF_NO_GPU=1`. Never set in normal use.
        if std::env::var_os("KITAB_PDF_NO_GPU").is_some() {
            static SAID: std::sync::OnceLock<()> = std::sync::OnceLock::new();
            SAID.get_or_init(|| trace_gpu("gpu: KITAB_PDF_NO_GPU is set, pages stay on the CPU"));
            return self.note_fallback("KITAB_PDF_NO_GPU");
        }
        // A rotated page keeps the old behaviour (the CPU path draws it as-is).
        if req.rotation % 360 != 0 {
            return self.note_fallback("rotation");
        }
        let doc_handle = doc;
        let Some(doc) = self.doc(doc_handle) else {
            return None;
        };
        if doc.closed.load(Ordering::Acquire) {
            return None;
        }
        self.render_on_gpu_document(doc_handle, &doc, req)
    }

    fn render_on_gpu_document(
        &self,
        doc_handle: DocHandle,
        doc: &Doc,
        req: &RenderRequest,
    ) -> Option<SharedPage> {
        let scale = f64::from(req.scale.max(0.01));
        let width = (f64::from(
            doc.pdf
                .pages()
                .get(req.page as usize)?
                .render_dimensions()
                .0,
        ) * scale)
            .round();
        let height = (f64::from(
            doc.pdf
                .pages()
                .get(req.page as usize)?
                .render_dimensions()
                .1,
        ) * scale)
            .round();
        // Only the pixels this request actually asks for count: a 512x512 tile
        // of a page zoomed to 10x is cheap, and refusing it sent every tile of a
        // deep zoom to the CPU, where each one costs as much as a whole page
        // (M02632: the page stayed soft for seconds).
        let (pixels_w, pixels_h) = match req.tile {
            Some(tile) => (f64::from(tile.w), f64::from(tile.h)),
            None => (width, height),
        };
        if pixels_w * pixels_h > f64::from(MAX_PAGE_PIXELS) {
            return self.note_fallback("pixel budget");
        }
        // Key the requested output mode before compiling the page. Ink/paper
        // are immutable properties of this open document, so a hit needs no
        // PageScene, even after the four-page scene cache has evicted it.
        let mask_key = (req.tile.is_none() && mask_pages_enabled()).then(|| {
            GpuMaskKey::new(
                kitab_render_gpu::text_contrast_gamma(),
                kitab_render_gpu::text_contrast_gain(),
            )
        });
        let key = GpuRenderKey::new(doc_handle, req, mask_key);
        let cache_allowed = std::env::var_os("KITAB_PDF_NO_GPU_CACHE").is_none();
        if let Ok(mut gpu) = self.gpu.lock() {
            if doc.closed.load(Ordering::Acquire) {
                return None;
            }
            if cache_allowed
                && !gpu.cache_disabled
                && let Some(image) = gpu.cached_page(&key)
            {
                trace_gpu(&format!(
                    "gpu: cache hit page {} {:?} -> {}x{} handle=0x{:x}",
                    req.page, req.tile, image.width, image.height, image.handle
                ));
                return Some(SharedPage {
                    handle: image.handle,
                    width: image.width,
                    height: image.height,
                    mask: image.mask,
                });
            }
        }
        if doc.closed.load(Ordering::Acquire) {
            return None;
        }
        let scene = match compiled_scene(&doc, req.page) {
            Ok(scene) => scene,
            Err(_) => return self.note_fallback("scene"),
        };
        if doc.closed.load(Ordering::Acquire) {
            return None;
        }

        // Opening the renderer costs ~0.7 s, so this thread never does it: ask
        // for a background warm-up and let this page, and the ones that arrive
        // while it opens, be drawn by the CPU.
        let ready = self
            .gpu
            .lock()
            .map(|gpu| !doc.closed.load(Ordering::Acquire) && gpu.renderer.is_some())
            .unwrap_or(false);
        if !ready {
            trace_gpu(&format!(
                "gpu: page {} while the renderer opens (drawn on the CPU)",
                req.page
            ));
            warm_in_background(&self.gpu);
            return None;
        }
        let mut gpu = match self.gpu.lock() {
            Ok(gpu) => gpu,
            Err(_) => return None,
        };
        if doc.closed.load(Ordering::Acquire) {
            return None;
        }
        // A tile is asked for in device pixels and must come back exactly that
        // size, at the offset it would have had in the whole page: the same
        // geometry rule the CPU tile path follows.
        // A page of ink on paper only needs one byte per pixel: the mask says
        // how much of the ink is there, and the window tints it (D23). Tiles
        // stay colour — they are small and few.
        let tint = if mask_key.is_some() && scene.items.len() < 50_000 {
            scene.monochrome_ink().map(|ink| kitab_core::MaskTint {
                ink: [ink; 3],
                paper: [1.0; 3],
            })
        } else {
            None
        };
        let cache_enabled = !gpu.cache_disabled && cache_allowed;
        // Another queued request may have completed while this one compiled.

        if cache_enabled && let Some(image) = gpu.cached_page(&key) {
            trace_gpu(&format!(
                "gpu: cache hit page {} {:?} -> {}x{} handle=0x{:x}",
                req.page, req.tile, image.width, image.height, image.handle
            ));
            return Some(SharedPage {
                handle: image.handle,
                width: image.width,
                height: image.height,
                mask: image.mask,
            });
        }
        let rendered = {
            let Some(renderer) = gpu.renderer.as_mut() else {
                return None;
            };
            match (tint, req.tile) {
                (Some(tint), _) => {
                    let contrast = mask_key.expect("mask tint has a contrast snapshot");
                    renderer.render_page_masked_with_contrast(
                        &scene,
                        scale,
                        tint,
                        f32::from_bits(contrast.gamma),
                        f32::from_bits(contrast.gain),
                    )
                }
                (None, Some(tile)) => {
                    let bounds = tile_bounds(&doc, req.page, &scene);
                    renderer.render_tile(
                        &scene,
                        scale,
                        (tile.x, tile.y),
                        (tile.w, tile.h),
                        Some(&bounds),
                    )
                }
                (None, None) => {
                    // A page too big for one vello scene is drawn in chunks: that
                    // needs its per-item bounds as well (D26).
                    let bounds = tile_bounds(&doc, req.page, &scene);
                    renderer.render_page_with(&scene, scale, Some(&bounds))
                }
            }
        };
        // How much video memory this engine holds: the user asked whether it
        // fills up (M02632), so every line says it.
        let (bytes, textures) = gpu
            .renderer
            .as_ref()
            .map(|renderer| (renderer.texture_bytes(), renderer.page_count()))
            .unwrap_or((0, 0));
        match rendered {
            Ok(image) => {
                if cache_enabled
                    && !doc.closed.load(Ordering::Acquire)
                    && let Some(token) = gpu
                        .renderer
                        .as_ref()
                        .and_then(|renderer| renderer.page_token(&image))
                {
                    gpu.results.insert(key, CachedGpuPage { image, token });
                }
                gpu.pages += 1;
                gpu.last_use = Some(std::time::Instant::now());
                gpu.renders_since_release += 1;
                trace_gpu(&format!(
                    "gpu: page {} {:?} -> {}x{}{} shared handle=0x{:x} [{} textures, {:.0} MB]",
                    req.page,
                    req.tile,
                    image.width,
                    image.height,
                    if image.mask.is_some() { " mask" } else { "" },
                    image.handle,
                    textures,
                    bytes as f64 / (1024.0 * 1024.0)
                ));
                Some(SharedPage {
                    handle: image.handle,
                    width: image.width,
                    height: image.height,
                    mask: image.mask,
                })
            }
            Err(error) => {
                // `Unsupported::SoftMask` lands here (and so would a lost
                // device): the page is drawn on the CPU instead of failing.
                trace_gpu(&format!("gpu: page {} fell back ({error:#})", req.page));
                gpu.fallbacks += 1;
                None
            }
        }
    }

    fn note_fallback(&self, reason: &str) -> Option<SharedPage> {
        trace_gpu(&format!("gpu: page fell back ({reason})"));
        if let Ok(mut gpu) = self.gpu.lock() {
            gpu.fallbacks += 1;
        }
        None
    }

    /// Pages the GPU drew, and pages it handed back to the CPU.
    pub fn gpu_counts(&self) -> (u64, u64) {
        self.gpu
            .lock()
            .map(|gpu| (gpu.pages, gpu.fallbacks))
            .unwrap_or((0, 0))
    }

    /// Completed requests reused without encoding, rasterizing or allocating.
    pub fn gpu_cache_hits(&self) -> u64 {
        self.gpu.lock().map(|gpu| gpu.cache_hits).unwrap_or(0)
    }

    /// Enable exact result reuse for this engine. Benchmarks can disable it to
    /// keep measuring real raster work; KITAB_PDF_NO_GPU_CACHE also disables it.
    pub fn set_gpu_cache_enabled(&self, enabled: bool) {
        if let Ok(mut gpu) = self.gpu.lock() {
            gpu.cache_disabled = !enabled;
            gpu.results.clear();
        }
    }

    /// Release renderer-owned page textures, as the idle reaper does. Imported
    /// window textures keep their own reference; future requests draw anew.
    pub fn release_gpu_textures(&self) -> u64 {
        self.gpu
            .lock()
            .map(|mut gpu| gpu.release_textures())
            .unwrap_or(0)
    }

    /// How many times the GPU renderer copied pixels back to the CPU.
    ///
    /// The display path must keep this at zero (that is the point of the shared
    /// texture); only diagnostics raise it, so a test can assert it.
    pub fn gpu_readbacks(&self) -> u64 {
        self.gpu
            .lock()
            .ok()
            .and_then(|gpu| gpu.renderer.as_ref().map(|renderer| renderer.readbacks()))
            .unwrap_or(0)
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
            closed: AtomicBool::new(false),
            path: path.to_path_buf(),
            annotated_pages,
            text: Mutex::new(HashMap::new()),
            scenes: Mutex::new(SceneCache::default()),
            tile_bounds: Mutex::new(HashMap::new()),
        });
        // The GPU renderer is not warmed here: opening it costs ~0.7 s and
        // every caller of `open` would pay for it (tests included). The app
        // asks for it explicitly at startup (`RoutingEngine::warm_gpu`), and a
        // page request starts it if nobody has (decisions D20).
        Ok((self.insert(doc), info))
    }

    fn render(&self, doc: DocHandle, req: RenderRequest) -> Result<Option<Bitmap>, String> {
        let _render = RenderInFlight::new(&self.rendering);
        self.render_bitmap(doc, req)
    }

    fn rendering(&self) -> bool {
        self.rendering.load(Ordering::Relaxed) > 0
    }

    fn set_generation(&self, doc: DocHandle, generation: u64) {
        if let Some(doc) = self.doc(doc) {
            doc.generation.store(generation, Ordering::Relaxed);
        }
    }

    /// GPU first, CPU when the GPU cannot draw this page (decisions D20).
    fn render_shared(
        &self,
        doc: DocHandle,
        req: RenderRequest,
    ) -> Result<Option<Rendered>, String> {
        let _render = RenderInFlight::new(&self.rendering);
        let Some(document) = self.doc(doc) else {
            return Err("document is closed".to_string());
        };
        if req.generation < document.generation.load(Ordering::Relaxed) {
            return Ok(None);
        }
        if let Some(shared) = self.render_on_gpu(doc, &req) {
            return Ok(Some(Rendered::Shared(shared)));
        }
        self.render_bitmap(doc, req)
            .map(|rendered| rendered.map(Rendered::Bytes))
    }

    fn links(&self, doc: DocHandle, page: u32) -> Vec<Link> {
        let Some(doc) = self.doc(doc) else {
            return Vec::new();
        };
        page_links(&doc.pdf, page as usize)
            .unwrap_or_default()
            .into_iter()
            .map(|link| Link {
                rect: kitab_core::RectPt {
                    x: link.x,
                    y: link.y,
                    w: link.w,
                    h: link.h,
                },
                target: match link.target {
                    LinkRef::Uri(uri) => LinkTarget::Uri(uri),
                    LinkRef::Page(page, y) => LinkTarget::Page { page, y },
                },
            })
            .collect()
    }

    fn find(
        &self,
        doc: DocHandle,
        query: &str,
        options: FindOptions,
        on_hit: &mut dyn FnMut(FindHit) -> bool,
    ) {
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

    fn find_page(
        &self,
        doc: DocHandle,
        page: u32,
        query: &str,
        options: FindOptions,
    ) -> Vec<FindHit> {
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
        if let Ok(mut docs) = self.docs.lock()
            && let Some(document) = docs.remove(&doc)
        {
            document.closed.store(true, Ordering::Release);
        }
        // Never hold docs and gpu together: a render resolves its document
        // before taking gpu, and the reaper takes only gpu.
        if let Ok(mut gpu) = self.gpu.lock() {
            gpu.results.remove_doc(doc);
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
    annots.iter::<Dict<'_>>().any(|annot| {
        annot
            .get::<Name<'_>>(b"Subtype")
            .is_none_or(|name| name.as_str() != "Link")
    })
}

/// Convert a vello pixmap (premultiplied RGBA, top row first) into kitab's `Bitmap` layout,
/// which is the same pixels with red and blue swapped (BGRA).
pub fn to_bitmap(pixmap: &vello_cpu::Pixmap) -> Bitmap {
    let (width, height) = (u32::from(pixmap.width()), u32::from(pixmap.height()));
    // The renderer always paints on white, so every pixel is opaque and premultiplied alpha
    // equals straight alpha: only the channel order has to change. Copy once and swap in
    // place, as 32-bit stores rather than four byte writes per pixel.
    let mut bgra = pixmap.data_as_u8_slice().to_vec();
    kitab_render_cpu::pixels::swap_red_blue(&mut bgra);
    Bitmap {
        width,
        height,
        bgra,
    }
}
/// Swap the red and blue channels of a straight-alpha RGBA buffer, as 32-bit words so the
/// compiler vectorises it.
fn swap_red_blue(buffer: &mut [u8]) {
    kitab_render_cpu::pixels::swap_red_blue(buffer);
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

    /// Start opening the GPU renderer while the shell is still painting.
    ///
    /// The device costs ~0.7 s to open (decisions D20), so it is started here at
    /// startup instead of in front of somebody's first page.
    pub fn warm_gpu(&self) {
        self.pdf.warm_gpu_in_background();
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

    /// Close the fallback handle kept for `path`, if there is one.
    ///
    /// Writing a PDF (`write_marks`, a page tool, printing) rewrites the very file that
    /// handle has open, which Windows refuses (`ERROR_SHARING_VIOLATION`); the handle opens
    /// again on the next annotation read (D29).
    fn close_fallback(&self, path: &Path) {
        let handle = self
            .fallback_docs
            .lock()
            .ok()
            .and_then(|mut docs| docs.remove(path));
        if let Some(handle) = handle {
            self.fallback.close(handle);
        }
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
                if let Ok(mut file) = std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(&path)
                {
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

    /// The same routing as [`DocEngine::render`], except that a page this engine
    /// draws itself comes back as a GPU texture when it can (decisions D20).
    fn render_shared(
        &self,
        doc: DocHandle,
        req: RenderRequest,
    ) -> Result<Option<Rendered>, String> {
        if !self.is_pdf(doc) {
            return self.fallback.render_shared(doc, req);
        }
        let pdf_handle = Self::strip_pdf_bit(doc);
        if self.pdf.fallback_reason(pdf_handle, req.page).is_some()
            && let Some(fallback_handle) = self.fallback_for(pdf_handle)
        {
            // The fallback engine draws widget appearances on the CPU; its pages
            // arrive as bytes, which the reader uploads as before.
            if let Ok(rendered) = self.fallback.render_shared(fallback_handle, req) {
                return Ok(rendered);
            }
        }
        self.pdf.render_shared(pdf_handle, req)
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
        let handle = self.fallback_for(Self::strip_pdf_bit(doc)).ok_or_else(|| {
            "this document cannot be filled in without the fallback engine".to_string()
        })?;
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

    // ── everything that writes, and everything only MuPDF can answer ──
    //
    // The PDF path parses and draws; the fallback engine still owns page tools, signing,
    // passwords, export, pictures-to-PDF, saving marks and printing (D14). Each one is
    // delegated here so the reader never learns which engine is under a tab: without these,
    // the trait's defaults answered "this engine can't save marks" and Save failed on every
    // PDF (D29).

    fn open_styled(
        &self,
        path: &Path,
        password: Option<&str>,
        style: kitab_core::BookStyle,
    ) -> Result<(DocHandle, DocInfo), OpenError> {
        if is_pdf_path(path) {
            // A PDF has no book layout to apply; opening it twice would only cost time.
            return self.open(path, password);
        }
        let (handle, info) = self.fallback.open_styled(path, password, style)?;
        self.remember(handle, Owner::Fallback);
        Ok((handle, info))
    }

    fn page_tool(
        &self,
        src: &Path,
        password: Option<&str>,
        op: &PageOp,
        out: &Path,
    ) -> Result<String, String> {
        self.close_fallback(out);
        self.fallback.page_tool(src, password, op, out)
    }

    fn signatures(
        &self,
        src: &Path,
        password: Option<&str>,
    ) -> Result<Vec<SignatureCheck>, String> {
        self.fallback.signatures(src, password)
    }

    fn signer_of(&self, key_file: &Path, password: &str) -> Result<(String, String), String> {
        self.fallback.signer_of(key_file, password)
    }

    fn sign_pdf(&self, src: &Path, req: &SignRequest, out: &Path) -> Result<(), String> {
        self.fallback.sign_pdf(src, req, out)
    }

    fn trusted_certs(&self) -> Vec<TrustedCert> {
        self.fallback.trusted_certs()
    }

    fn trust_cert(&self, file: &Path) -> Result<Vec<String>, String> {
        self.fallback.trust_cert(file)
    }

    fn untrust_cert(&self, path: &Path) -> Result<(), String> {
        self.fallback.untrust_cert(path)
    }

    fn set_password(
        &self,
        src: &Path,
        password: Option<&str>,
        new_password: Option<&str>,
        out: &Path,
    ) -> Result<(), String> {
        self.close_fallback(out);
        self.fallback.set_password(src, password, new_password, out)
    }

    fn export_document(
        &self,
        src: &Path,
        password: Option<&str>,
        kind: ExportKind,
        out: &Path,
    ) -> Result<Exported, String> {
        self.fallback.export_document(src, password, kind, out)
    }

    fn images_to_pdf(&self, inputs: &[PathBuf], out: &Path) -> Result<u32, String> {
        self.fallback.images_to_pdf(inputs, out)
    }

    /// Save the reader's marks into the file (Save, and every annotation change).
    fn write_marks(
        &self,
        src: &Path,
        password: Option<&str>,
        marks: &[kitab_core::Mark],
        edits: &[kitab_core::AnnotEdit],
        out: &Path,
    ) -> Result<usize, String> {
        self.close_fallback(src);
        self.close_fallback(out);
        self.fallback.write_marks(src, password, marks, edits, out)
    }

    fn write_pdf(&self, doc: DocHandle, pages: &[u32], out: &Path) -> Result<u32, String> {
        if !self.is_pdf(doc) {
            return self.fallback.write_pdf(doc, pages, out);
        }
        let handle = self.fallback_for(Self::strip_pdf_bit(doc)).ok_or_else(|| {
            "this document cannot be printed without the fallback engine".to_string()
        })?;
        self.fallback.write_pdf(handle, pages, out)
    }

    fn rendering(&self) -> bool {
        self.pdf.rendering() || self.fallback.rendering()
    }

    fn shrink_caches(&self) {
        self.pdf.shrink_caches();
        self.fallback.shrink_caches();
    }

    fn release_extra(&self, doc: DocHandle) {
        if !self.is_pdf(doc) {
            self.fallback.release_extra(doc);
            return;
        }
        let pdf_handle = Self::strip_pdf_bit(doc);
        self.pdf.release_extra(pdf_handle);
        if let Some(path) = self.pdf.path_of(pdf_handle) {
            self.close_fallback(&path);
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
        rect: kitab_core::RectPt {
            x: glyph.x,
            y: glyph.y,
            w: glyph.w,
            h: glyph.h,
        },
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
            let height = chars
                .iter()
                .map(|c| c.rect.h)
                .fold(0.0_f32, f32::max)
                .max(1.0);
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
        let mutated = if options.match_case {
            text.to_string()
        } else {
            text.to_lowercase()
        };
        if options.ignore_diacritics {
            strip_diacritics(&mutated)
        } else {
            mutated
        }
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
                    let ordinal = chars
                        .iter()
                        .filter(|c| c.line as usize == line_index)
                        .count();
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
            hits.push(FindHit {
                page,
                quads,
                context: line.text.clone(),
            });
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
                let height = current
                    .iter()
                    .map(|c| c.rect.h)
                    .fold(0.0_f32, f32::max)
                    .max(1.0);
                if ch.rect.x - right > height * 0.25 && !text.ends_with(' ') {
                    text.push(' ');
                }
            }
            offsets.push(text.len());
            text.push(ch.ch);
            previous_right = Some(ch.rect.x + ch.rect.w);
        }
        lines.push(LineText {
            text,
            chars: current.clone(),
            offsets,
        });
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
    text.chars()
        .filter(|ch| !('\u{0300}'..='\u{036f}').contains(ch))
        .collect()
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

/// Per-item bounds of one page, computed on the first tile request.
///
/// Below [`TILE_BOUNDS_MIN_ITEMS`] the pass is not worth it (and the tile path
/// already fits), so an empty slice is returned, which culls nothing.
fn tile_bounds(
    doc: &Doc,
    page: u32,
    scene: &kitab_pdf_scene::PageScene,
) -> Arc<Vec<Option<kitab_pdf_scene::kurbo::Rect>>> {
    const TILE_BOUNDS_MIN_ITEMS: usize = 20_000;
    if scene.items.len() < TILE_BOUNDS_MIN_ITEMS {
        return Arc::new(Vec::new());
    }
    if let Ok(cache) = doc.tile_bounds.lock()
        && let Some(bounds) = cache.get(&page)
    {
        return Arc::clone(bounds);
    }
    let started = std::time::Instant::now();
    let bounds = Arc::new(scene.item_bounds());
    trace_gpu(&format!(
        "gpu: page {page} bounds of {} items in {} ms",
        bounds.len(),
        started.elapsed().as_millis()
    ));
    if let Ok(mut cache) = doc.tile_bounds.lock() {
        if cache.len() > SCENE_CACHE_PAGES {
            cache.clear();
        }
        cache.insert(page, Arc::clone(&bounds));
    }
    bounds
}

fn compiled_scene(doc: &Doc, page: u32) -> Result<Arc<kitab_pdf_scene::PageScene>, String> {
    if let Ok(cache) = doc.scenes.lock()
        && let Some(scene) = cache.pages.get(&page)
    {
        return Ok(scene.clone());
    }
    let started = std::time::Instant::now();
    let (scene, _skipped) = kitab_pdf_scene::device::compile_page(&doc.pdf, page as usize)
        .map_err(|error| error.to_string())?;
    let elapsed = started.elapsed();
    if elapsed.as_millis() > 30
        && let Some(path) = std::env::var_os("KITAB_PDF_TRACE")
    {
        use std::io::Write as _;
        if let Ok(mut file) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
        {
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
/// See the mask shader in `kitab-render-gpu`: the power curve that darkens partial
/// coverage of ink. `1.0` changes nothing; smaller values thicken thin strokes, the way
/// Adobe's stem darkening does for unhinted text. `KITAB_PDF_TEXT_GAMMA` overrides it.
fn text_contrast_gamma() -> f32 {
    std::env::var("KITAB_PDF_TEXT_GAMMA")
        .ok()
        .and_then(|value| value.trim().parse::<f32>().ok())
        .filter(|gamma| (0.2..=1.0).contains(gamma))
        .unwrap_or_else(|| kitab_core::text_contrast::text_contrast().0)
}

/// How much the coverage is widened on top of the gamma (see the GPU shader's `pad1`).
/// `1.0` leaves the stroke width alone; `KITAB_PDF_TEXT_GAIN` overrides.
fn text_contrast_gain() -> f32 {
    std::env::var("KITAB_PDF_TEXT_GAIN")
        .ok()
        .and_then(|value| value.trim().parse::<f32>().ok())
        .filter(|gain| (1.0..=2.0).contains(gain))
        .unwrap_or_else(|| kitab_core::text_contrast::text_contrast().1)
}

/// Apply [`text_contrast_gamma`] to a monochrome page: luma back to coverage, through the
/// curve, and out again. Grey pixels only, so `r = g = b` afterwards.
fn text_contrast(bgra: &mut [u8], ink: f32) {
    kitab_render_cpu::pixels::text_contrast(bgra, ink, text_contrast_gamma(), text_contrast_gain());
}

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
        &SceneOptions {
            scale,
            white_background: true,
        },
        &mut bgra,
    );
    swap_red_blue(&mut bgra);
    // A page of ink on paper gets the same coverage curve the GPU mask pass applies
    // (D31): vello has no hinting, so unhinted stems land between pixels and a
    // two-pixel stroke comes out as two 60 % grey ones. Without this the CPU fallback
    // (and `KITAB_PDF_NO_GPU`) would look lighter than the GPU path for the same page.
    if let Some(ink) = scene.monochrome_ink() {
        text_contrast(&mut bgra, ink);
    }
    Bitmap {
        width,
        height,
        bgra,
    }
}
