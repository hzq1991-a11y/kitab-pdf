//! A [`kitab_ui::engine::DocEngine`] that renders PDFs with the hayro scene pipeline.
//!
//! `kitab-ui` talks to this trait, never to MuPDF directly, so plugging this engine in for
//! `.pdf` files needs no change inside the reader, the tile cache or the scroll code — only
//! the app's engine choice changes.
//!
//! What works today: opening (with a password), page sizes, and rendering whole pages or
//! tiles into the `Bitmap` layout the UI expects (BGRA, premultiplied, top-down, white
//! paper). Selection and search share the native text layer. The router supplements
//! metadata and delegates forms, writing and page tools to the fallback engine.

use kitab_core::{
    Bitmap, BookLayout, DocInfo, FindHit, FindOptions, Format, ImageDecodeQuality,
    ImageRenderSettings, ImageScaling, Link, LinkTarget, OpenError, OutlineItem, Permissions,
    RenderRequest, Rendered, SharedPage, SignatureCheck, SizePt, TextChar,
};
use kitab_pdf_scene::device::{DEFAULT_DETAIL, SceneInfo, compile_page_at_when};
use kitab_pdf_scene::hayro_syntax::Pdf;
use kitab_pdf_scene::text::{GlyphChar, LinkRef, page_links, reading_chars};
use kitab_render_cpu::image_cache::{ImageCacheArena, ImagePixmapCache};
use kitab_render_cpu::native::{
    SceneOptions, render_into_cached_when, render_with_transform_cached_when,
    render_with_transform_indexed_cached_when,
};
use kitab_ui::engine::{
    DocEngine, DocHandle, ExportKind, Exported, PageOp, SignRequest, TrustedCert, Wanted,
};
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

mod area_cache;
mod byte_admission;
mod pipeline_trace;
mod scene_flight;
mod scene_work;
mod work_memory;
#[cfg(test)]
use area_cache::area_scene_when;
use area_cache::{AreaCache, AreaKey};
use byte_admission::ByteAdmission;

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
    image_settings: u64,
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
            image_settings: 0,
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

#[cfg(test)]
mod adaptive_policy_tests;

#[cfg(test)]
mod deep_zoom_tests;

#[cfg(test)]
mod cancellation_tests;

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
    window_luid: Option<u64>,
    renderer: Option<kitab_render_gpu::GpuRenderer>,
    results: GpuResultCache,
    cache_hits: u64,
    cache_disabled: bool,
    /// A background thread is opening the renderer right now.
    warming: bool,
    unavailable: bool,
    /// How many pages it has drawn, for the trace log and the tests.
    pages: u64,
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
    let luid = {
        let Ok(mut state) = gpu.lock() else {
            return;
        };
        if state.renderer.is_some() || state.unavailable || state.warming {
            return;
        }
        state.warming = true;
        state.window_luid
    };
    trace_gpu("gpu: opening the renderer in the background");
    let gpu_thread = Arc::clone(gpu);
    let spawned = std::thread::Builder::new()
        .name("kitab-gpu-warm".to_string())
        .spawn(move || {
            let started = std::time::Instant::now();
            let opened = kitab_render_gpu::GpuRenderer::for_adapter(luid);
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
    /// Reused only when a diagnosed page needs the independent renderer.
    password: Option<String>,
    /// Failures discovered while interpreting a page. Rejected scenes are never cached.
    unsupported_pages: Mutex<HashMap<u32, &'static str>>,
    /// One flag per page: the page has annotations, whose appearances hayro does not draw.
    annotated_pages: Vec<bool>,
    /// Extracted characters per page, so selection and search do not re-run the interpreter.
    text: Mutex<HashMap<u32, Arc<Vec<TextChar>>>>,
    /// Compiled scenes, keyed by page: zooming re-renders one page many times.
    scenes: Mutex<SceneCache>,
    scene_flights: scene_flight::FlightTable<(u32, u64), CachedScene>,
    /// Shared Area filters, keyed by page, revision, source identity and exact scale.
    area_flights: scene_flight::FlightTable<AreaKey, kitab_pdf_scene::PageScene>,
    /// Premultiplied copies of source images, keyed by scene identity and image buffer.
    /// This document's scope in the engine-wide arena: the arena bounds the total, and
    /// closing the document releases only these entries.
    image_cache: ImagePixmapCache,
    #[cfg(test)]
    compile_hook: Option<Arc<dyn Fn(u32, f32) + Send + Sync>>,
    #[cfg(test)]
    area_hook: Option<Arc<dyn Fn(u32, f64) + Send + Sync>>,
    /// Immutable spatial index, keyed by page: a tile needs it to find the
    /// drawings that can reach it without scanning a 233k-item page every time
    /// (M02632). Only filled for pages big enough to need it.
    tile_bounds: Mutex<
        HashMap<
            u32,
            (
                std::sync::Weak<kitab_pdf_scene::PageScene>,
                Arc<kitab_render_gpu::scene::SceneIndex>,
            ),
        >,
    >,
    /// Legacy per-item bounds used by the GPU tile/chunk path. Kept separate
    /// from the CPU spatial index while the GPU candidate is evaluated.
    gpu_bounds: Mutex<
        HashMap<
            u32,
            (
                std::sync::Weak<kitab_pdf_scene::PageScene>,
                Arc<Vec<Option<kitab_pdf_scene::kurbo::Rect>>>,
            ),
        >,
    >,
}

impl Drop for Doc {
    fn drop(&mut self) {
        // Parsed outline fonts are shared across pages of this document only.
        // Release this document's share as soon as its last handle goes away.
        kitab_pdf_scene::release_document_fonts(self.pdf.instance_id());
    }
}

/// Cancellation is distinct from a GPU failure: cancelled work must not start a CPU draw.
enum GpuAttempt {
    Rendered(SharedPage),
    Fallback,
    Cancelled,
}

/// This predicate runs under the scene/GPU lock and on chunk workers. It must only read
/// request state; callers must supply a fast `wanted` callback that never re-enters the engine.
fn request_is_current(
    doc: &Doc,
    req: &RenderRequest,
    wanted: &kitab_render_gpu::RenderCheck<'_>,
) -> bool {
    !doc.closed.load(Ordering::Acquire)
        && req.generation >= doc.generation.load(Ordering::Relaxed)
        && wanted()
}

/// Take the engine-wide GPU lock without parking a cancelled request on it.
///
/// A software-adapter frame or a chunked vector page can keep the lock for
/// hundreds of milliseconds. A request that was superseded while it waited must
/// stop here instead of occupying a background worker (and taking the lock
/// ahead of a visible request) just to observe its own cancellation.
fn lock_gpu_while<'a>(
    gpu: &'a Mutex<Gpu>,
    check: &Wanted,
) -> Option<std::sync::MutexGuard<'a, Gpu>> {
    loop {
        if !check() {
            return None;
        }
        match gpu.try_lock() {
            Ok(guard) => return Some(guard),
            Err(std::sync::TryLockError::Poisoned(poisoned)) => return Some(poisoned.into_inner()),
            Err(std::sync::TryLockError::WouldBlock) => {
                std::thread::sleep(std::time::Duration::from_micros(250));
            }
        }
    }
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

/// Which rasterizer `render_shared` should prefer for PDF pages.
///
/// `Auto` keeps GPU-first rendering for small pages and discrete GPUs. On an
/// integrated or software adapter, a whole page that has more than the
/// single-scene drawing ceiling and contains no images is sent straight to
/// the native CPU rasterizer instead of paying for a chunked Vello encode and
/// GPU wait. Existing GPU result-cache hits are still served first.
///
/// `KITAB_PDF_RENDERER=auto|gpu|cpu` selects the initial policy. `gpu` keeps
/// the old GPU-first behavior and `cpu` bypasses the GPU for PDF pages.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum RendererPolicy {
    Auto = 0,
    Gpu = 1,
    Cpu = 2,
}

impl RendererPolicy {
    fn code(self) -> u8 {
        self as u8
    }

    fn from_code(code: u8) -> Self {
        match code {
            1 => Self::Gpu,
            2 => Self::Cpu,
            _ => Self::Auto,
        }
    }

    fn from_env() -> Self {
        let Some(value) = std::env::var_os("KITAB_PDF_RENDERER") else {
            return Self::Auto;
        };
        match value.to_string_lossy().trim().to_ascii_lowercase().as_str() {
            "auto" => Self::Auto,
            "gpu" => Self::Gpu,
            "cpu" => Self::Cpu,
            other => {
                trace_gpu(&format!(
                    "renderer: unknown KITAB_PDF_RENDERER={other:?}, using auto"
                ));
                Self::Auto
            }
        }
    }
}

/// The automatic route is deliberately narrow: it must be a whole-page
/// vector request on an adapter that shares memory with the CPU, large enough
/// that the GPU's single-scene ceiling forces chunking, with no raster images
/// that the CPU would have to copy/premultiply for every draw. Everything else
/// keeps the established GPU-first route. D116 measured this case (ZZZ4 page 7,
/// 101,149 vector items, no images) at 69–120 ms on the native CPU rasterizer
/// versus 146–228 ms through the chunked GPU path on an Intel integrated GPU.
fn auto_prefers_cpu(
    policy: RendererPolicy,
    integrated_or_software: bool,
    scene_items: usize,
    scene_has_images: bool,
    tile_request: bool,
) -> bool {
    policy == RendererPolicy::Auto
        && integrated_or_software
        && !tile_request
        && scene_items > kitab_render_gpu::scene::MAX_ITEMS
        && !scene_has_images
}

/// Renders PDFs through `kitab-pdf-scene` instead of MuPDF.
pub struct PdfSceneEngine {
    next: AtomicU64,
    docs: Mutex<HashMap<DocHandle, Arc<Doc>>>,
    gpu: Arc<Mutex<Gpu>>,
    /// GPU fallbacks and automatic CPU routing are counted outside the GPU
    /// mutex: a fallback must not wait for a long render merely to increment a
    /// diagnostic, and the CPU route must stay independent of the GPU lock.
    gpu_fallbacks: AtomicU64,
    gpu_policy_skips: AtomicU64,
    rendering: AtomicU64,
    /// Low bits hold options; upper bits are a monotonically increasing revision.
    /// Publishing settings never waits for scene compilation or GPU submission.
    image_settings: Arc<AtomicU64>,
    scene_admission: scene_flight::HeavyAdmission,
    area_admission: scene_flight::HeavyAdmission,
    scene_memory: work_memory::WorkMemory,
    area_memory: work_memory::WorkMemory,
    /// Bytes of page-wide CPU image copies allowed to be in flight at once.
    draw_bytes: ByteAdmission,
    /// One bounded premultiplied-image LRU for every document this engine opens.
    image_cache: ImageCacheArena,
    /// Whether documents share `image_cache` (D2b). `KITAB_PDF_IMAGE_CACHE_SHARED=0`
    /// restores the pre-D2b shape, where each document owned a whole budget, for A/B runs.
    share_image_cache: bool,
    /// Pixel payloads shared across GPU encodings of the same scene (D1).
    /// `KITAB_PDF_GPU_BLOB_CACHE=0` disables reuse for same-binary A/B runs.
    gpu_blobs: kitab_render_gpu::image_blob_cache::ImageBlobCache,
    /// Backend preference, stored as a `RendererPolicy` discriminator.
    renderer_policy: AtomicU8,
}

/// Concurrent scene compilations across the engine. One compile is tens of
/// milliseconds of mostly CPU work; two overlap without starving drawing.
const SCENE_ADMISSION: usize = 2;
/// Concurrent Area filters. One filter is a whole-page resample bound by memory
/// bandwidth, so a second one does not add throughput: with two permits the
/// per-level time measured 11.5 ms -> 21-22 ms and the four-level wall stayed
/// flat (D64 A/B 2026-12-09). One at a time still removes the old cache-lock
/// coupling, which is what this change is for.
const AREA_ADMISSION: usize = 1;

/// Source-image bytes a CPU draw may copy and premultiply in flight.
///
/// `set_image_paint` allocates a pixmap of every source image and premultiplies
/// it per draw, even for a 128 px tile. Eight concurrent tiles of one
/// full-resolution scan therefore held the same ~103 MiB image eight times and
/// the probe peaked at ~1.0 GiB commit, against ~0.6 GiB for Area, whose level
/// is under 1 MiB (D65). 256 MiB admits one full scan copy plus a second small
/// page; `KITAB_PDF_DRAW_BYTES_MIB=0` disables the gate for A/B.
fn draw_budget() -> usize {
    let mib = std::env::var("KITAB_PDF_DRAW_BYTES_MIB")
        .ok()
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(256);
    if mib == 0 {
        usize::MAX
    } else {
        mib.saturating_mul(1 << 20)
    }
}

/// Whether every open document draws from one premultiplied-image budget (D2b).
///
/// Before D2b each document owned a full 128 MiB cache, so N open books could retain
/// N budgets. `KITAB_PDF_IMAGE_CACHE_SHARED=0` keeps the old shape for A/B evidence.
fn share_image_cache() -> bool {
    !std::env::var("KITAB_PDF_IMAGE_CACHE_SHARED").is_ok_and(|value| value.trim() == "0")
}

impl Default for PdfSceneEngine {
    fn default() -> Self {
        Self {
            next: AtomicU64::new(0),
            docs: Mutex::new(HashMap::new()),
            gpu: Arc::new(Mutex::new(Gpu::default())),
            gpu_fallbacks: AtomicU64::new(0),
            gpu_policy_skips: AtomicU64::new(0),
            rendering: AtomicU64::new(0),
            image_settings: Arc::new(AtomicU64::new(0)),
            scene_admission: scene_flight::HeavyAdmission::new(SCENE_ADMISSION),
            area_admission: scene_flight::HeavyAdmission::new(AREA_ADMISSION),
            scene_memory: work_memory::WorkMemory::default(),
            area_memory: work_memory::WorkMemory::default(),
            draw_bytes: ByteAdmission::new(draw_budget()),
            image_cache: ImageCacheArena::from_env(),
            share_image_cache: share_image_cache(),
            gpu_blobs: kitab_render_gpu::image_blob_cache::ImageBlobCache::from_env(),
            renderer_policy: AtomicU8::new(RendererPolicy::from_env().code()),
        }
    }
}

impl PdfSceneEngine {
    /// A fresh engine with no open documents.
    pub fn new() -> Self {
        Self::default()
    }

    /// Bind all shared renders, including after idle teardown, to GPUI's GPU.
    pub fn for_window(luid: u64) -> Self {
        trace_gpu(&format!("gpu: window adapter LUID {luid:#x}"));
        let engine = Self::new();
        engine.gpu.lock().unwrap().window_luid = Some(luid);
        engine
    }

    /// Which backend policy new PDF render requests follow.
    pub fn renderer_policy(&self) -> RendererPolicy {
        RendererPolicy::from_code(self.renderer_policy.load(Ordering::Acquire))
    }

    /// Override the backend policy for this engine. Existing cached GPU pages
    /// remain eligible under `Auto`; `Cpu` bypasses the GPU entirely.
    pub fn set_renderer_policy(&self, policy: RendererPolicy) {
        self.renderer_policy.store(policy.code(), Ordering::Release);
    }

    /// Reuse counters and retained bytes of the engine-wide image cache.
    ///
    /// Diagnostics only: the counters say whether page draws actually reused image
    /// bytes, which is what the tile benchmark needs to prove a speed-up. The figures
    /// cover every document this engine has open, not just `doc`.
    pub fn image_cache_stats(
        &self,
        doc: DocHandle,
    ) -> Option<kitab_render_cpu::image_cache::CacheStats> {
        self.doc(doc).map(|doc| doc.image_cache.stats())
    }

    /// Reuse counters and retained bytes of the engine's shared image cache.
    pub fn image_cache_arena_stats(&self) -> kitab_render_cpu::image_cache::CacheStats {
        self.image_cache.stats()
    }

    /// The image-cache handle a new document should draw from.
    fn image_cache_handle(&self) -> ImagePixmapCache {
        if self.share_image_cache {
            self.image_cache.handle()
        } else {
            ImageCacheArena::from_env().handle()
        }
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
        let luid = {
            let Ok(state) = self.gpu.lock() else {
                return;
            };
            if state.renderer.is_some() || state.unavailable {
                return;
            }
            state.window_luid
        };
        let started = std::time::Instant::now();
        let opened = kitab_render_gpu::GpuRenderer::for_adapter(luid);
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
    /// Annotation appearances are known at open time. Glyph, decode and unsupported
    /// paint failures are discovered on the first interpretation of a page.
    pub fn fallback_reason(&self, handle: DocHandle, page: u32) -> Option<&'static str> {
        let doc = self.doc(handle)?;
        if doc
            .annotated_pages
            .get(page as usize)
            .copied()
            .unwrap_or(false)
        {
            return Some("annotations");
        }
        let reason = doc.unsupported_pages.lock().ok()?.get(&page).copied();
        reason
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
    fn render_bitmap(
        &self,
        doc: DocHandle,
        req: RenderRequest,
        check: &Wanted,
    ) -> Result<Option<Bitmap>, String> {
        if !check() {
            return Ok(None);
        }
        let Some(doc) = self.doc(doc) else {
            return if check() {
                Err("document is closed".to_string())
            } else {
                Ok(None)
            };
        };
        if !request_is_current(&doc, &req, check.as_ref()) {
            return Ok(None);
        }
        let scene_check = || request_is_current(&doc, &req, check.as_ref());
        let image_settings = self.image_settings.load(Ordering::Acquire);
        let owned_doc = Arc::clone(&doc);
        let owned_check = Arc::clone(check);
        let generation = req.generation;
        let interest: Wanted = Arc::new(move || {
            !owned_doc.closed.load(Ordering::Acquire)
                && generation >= owned_doc.generation.load(Ordering::Relaxed)
                && owned_check()
        });
        let Some(scene) = self.shared_scene(
            &doc,
            req.page,
            scene_detail(req.scale),
            image_settings,
            Arc::clone(&interest),
        )?
        else {
            return Ok(None);
        };
        if !request_is_current(&doc, &req, check.as_ref()) {
            return Ok(None);
        }
        trace_gpu(&format!(
            "cpu: page={} scale={:.3} rotation={} tile={:?}",
            req.page, req.scale, req.rotation, req.tile
        ));
        let scale = f64::from(req.scale.max(0.01));
        let actual_scale = if req.tile.is_none() {
            let (width, height, _) = rotated_page(&scene, req.rotation);
            page_render_size(width, height, scale).0
        } else {
            scale
        };
        let Some(scene) = self.shared_area(
            &doc,
            req.page,
            scene,
            actual_scale,
            image_settings,
            interest,
        )?
        else {
            return Ok(None);
        };
        if !scene_check() {
            return Ok(None);
        }
        // Every source image of the page is copied and premultiplied for the
        // draw, so reserve its bytes (plus the output row buffer) before asking
        // for a pixmap. The permit is released when the bitmap is returned.
        let output_pixels = match req.tile {
            Some(tile) => u64::from(tile.w) * u64::from(tile.h),
            None => {
                let (width, height, _) = rotated_page(&scene, req.rotation);
                (f64::from(width) * scale).round().max(1.0) as u64
                    * (f64::from(height) * scale).round().max(1.0) as u64
            }
        };
        let estimate = area_cache::image_bytes(&scene.items).saturating_add(
            usize::try_from(output_pixels)
                .unwrap_or(usize::MAX)
                .saturating_mul(4),
        );
        let mut draw_timing =
            pipeline_trace::Trace::new("draw", &doc, req.page, image_settings, scale);
        let draw_started = std::time::Instant::now();
        let Some(_draw_permit) = self.draw_bytes.acquire(estimate, &scene_check) else {
            return Ok(None);
        };
        draw_timing.bytes(estimate, draw_started.elapsed());
        // Tiles use device pixels of the rotated page. Render directly into that
        // rectangle so a rotated tile never returns a whole-page stand-in.
        let bitmap = match req.tile {
            Some(tile) => {
                let index = tile_index(&doc, req.page, &scene);
                render_tile_bitmap_when(
                    &scene,
                    scale,
                    req.rotation,
                    tile,
                    &doc.image_cache,
                    index.as_deref(),
                    Some(&scene_check),
                )?
            }
            None => render_page_bitmap_when(
                &scene,
                scale,
                req.rotation,
                &doc.image_cache,
                Some(&scene_check),
            ),
        };
        let Some(bitmap) = bitmap else {
            return Ok(None);
        };
        if request_is_current(&doc, &req, check.as_ref()) {
            Ok(Some(bitmap))
        } else {
            Ok(None)
        }
    }

    /// Draw `req` on the GPU into a shared texture (decisions D20).
    ///
    /// Only `Fallback` requests a CPU draw. `Cancelled` ends the request without
    /// decoding or rendering it again through another backend.
    fn render_on_gpu(&self, doc: DocHandle, req: &RenderRequest, check: &Wanted) -> GpuAttempt {
        if !check() {
            return GpuAttempt::Cancelled;
        }
        // A switch for reproducing what a machine without a usable Direct3D 12
        // device sees (every page on the CPU, so a slow page stays slow): set
        // `KITAB_PDF_NO_GPU=1`. Never set in normal use.
        if std::env::var_os("KITAB_PDF_NO_GPU").is_some() {
            static SAID: std::sync::OnceLock<()> = std::sync::OnceLock::new();
            SAID.get_or_init(|| trace_gpu("gpu: KITAB_PDF_NO_GPU is set, pages stay on the CPU"));
            return self.note_fallback("KITAB_PDF_NO_GPU", check);
        }
        // Quarter-turn requests use the CPU's explicit page-to-tile transform.
        // The experimental root-affine GPU route did not pass the R5 resource
        // and multi-tile acceptance gates (see the R5 rotation probe/report).
        if req.rotation % 360 != 0 {
            return self.note_fallback("rotation", check);
        }
        let doc_handle = doc;
        let Some(doc) = self.doc(doc_handle) else {
            return GpuAttempt::Cancelled;
        };
        if !request_is_current(&doc, req, check.as_ref()) {
            return GpuAttempt::Cancelled;
        }
        self.render_on_gpu_document(doc_handle, &doc, req, check)
    }

    fn render_on_gpu_document(
        &self,
        doc_handle: DocHandle,
        doc: &Arc<Doc>,
        req: &RenderRequest,
        check: &Wanted,
    ) -> GpuAttempt {
        if !request_is_current(doc, req, check.as_ref()) {
            return GpuAttempt::Cancelled;
        }
        let scale = f64::from(req.scale.max(0.01));
        let Some(page) = doc.pdf.pages().get(req.page as usize) else {
            return GpuAttempt::Fallback;
        };
        let (page_width, page_height) = page.render_dimensions();
        let width = (f64::from(page_width) * scale).round();
        let height = (f64::from(page_height) * scale).round();
        // Only the pixels this request actually asks for count: a 512x512 tile
        // of a page zoomed to 10x is cheap, and refusing it sent every tile of a
        // deep zoom to the CPU, where each one costs as much as a whole page
        // (M02632: the page stayed soft for seconds).
        let (pixels_w, pixels_h) = match req.tile {
            Some(tile) => (f64::from(tile.w), f64::from(tile.h)),
            None => (width, height),
        };
        if !within_page_budget(pixels_w, pixels_h) {
            return self.note_fallback("pixel or edge budget", check);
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
        let mut key = GpuRenderKey::new(doc_handle, req, mask_key);
        key.image_settings = self.image_settings.load(Ordering::Acquire);
        let mut timing =
            pipeline_trace::Trace::new("gpu", doc, req.page, key.image_settings, scale);
        let cache_allowed = std::env::var_os("KITAB_PDF_NO_GPU_CACHE").is_none();
        if let Some(mut gpu) =
            timing.measure("gpu_cache_lock_wait", || lock_gpu_while(&self.gpu, check))
        {
            if !request_is_current(doc, req, check.as_ref()) {
                return GpuAttempt::Cancelled;
            }
            if doc
                .unsupported_pages
                .lock()
                .map_or(true, |pages| pages.contains_key(&req.page))
            {
                return GpuAttempt::Fallback;
            }
            if cache_allowed
                && !gpu.cache_disabled
                && let Some(image) = gpu.cached_page(&key)
            {
                trace_gpu(&format!(
                    "gpu: cache hit page {} {:?} -> {}x{} handle=0x{:x}",
                    req.page, req.tile, image.width, image.height, image.handle
                ));
                return GpuAttempt::Rendered(SharedPage {
                    handle: image.handle,
                    width: image.width,
                    height: image.height,
                    mask: image.mask,
                });
            }
        }
        if !request_is_current(doc, req, check.as_ref()) {
            return GpuAttempt::Cancelled;
        }
        let scene_check = || request_is_current(doc, req, check.as_ref());
        let owned_doc = Arc::clone(doc);
        let owned_check = Arc::clone(check);
        let generation = req.generation;
        let interest: Wanted = Arc::new(move || {
            !owned_doc.closed.load(Ordering::Acquire)
                && generation >= owned_doc.generation.load(Ordering::Relaxed)
                && owned_check()
        });
        let scene = match self.shared_scene(
            doc,
            req.page,
            scene_detail(req.scale),
            key.image_settings,
            Arc::clone(&interest),
        ) {
            Ok(Some(scene)) => scene,
            Ok(None) => return GpuAttempt::Cancelled,
            Err(_) => return self.note_fallback("scene", check),
        };
        if !request_is_current(doc, req, check.as_ref()) {
            return GpuAttempt::Cancelled;
        }

        // Opening the renderer costs ~0.7 s, so this thread never does it: ask
        // for a background warm-up and let this page, and the ones that arrive
        // while it opens, be drawn by the CPU.
        let (ready, integrated_or_software) = timing
            .measure("gpu_ready_lock_wait", || lock_gpu_while(&self.gpu, check))
            .map(|gpu| {
                (
                    request_is_current(doc, req, check.as_ref()) && gpu.renderer.is_some(),
                    gpu.renderer
                        .as_ref()
                        .is_some_and(|renderer| renderer.is_integrated_or_software()),
                )
            })
            .unwrap_or((false, false));
        if !request_is_current(doc, req, check.as_ref()) {
            return GpuAttempt::Cancelled;
        }
        if !ready {
            trace_gpu(&format!(
                "gpu: page {} while the renderer opens (drawn on the CPU)",
                req.page
            ));
            warm_in_background(&self.gpu);
            return GpuAttempt::Fallback;
        }
        if auto_prefers_cpu(
            self.renderer_policy(),
            integrated_or_software,
            scene.items.len(),
            scene_has_images(doc, req.page, &scene),
            req.tile.is_some(),
        ) {
            return self.note_cpu_preferred(req.page, check);
        }
        let scene =
            match self.shared_area(doc, req.page, scene, scale, key.image_settings, interest) {
                Ok(Some(scene)) => scene,
                Ok(None) => return GpuAttempt::Cancelled,
                Err(_) => return self.note_fallback("area scene", check),
            };
        if !scene_check() {
            return GpuAttempt::Cancelled;
        }
        // A zoom step inside one detail tier asks for the same source bytes at a
        // new scale. Sharing the payload keeps that step from copying the whole
        // image again (D1); entries die with the scene allocation.
        let payload_source = self.gpu_blobs.for_scene(&scene);
        let payloads: Option<&(dyn kitab_render_gpu::scene::ImagePayloads + Sync)> =
            Some(&payload_source);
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
        let mut gpu =
            match timing.measure("gpu_render_lock_wait", || lock_gpu_while(&self.gpu, check)) {
                Some(gpu) => gpu,
                None => return GpuAttempt::Cancelled,
            };
        if !request_is_current(doc, req, check.as_ref()) {
            return GpuAttempt::Cancelled;
        }
        // A tile is asked for in device pixels and must come back exactly that
        // size, at the offset it would have had in the whole page: the same
        // geometry rule the CPU tile path follows.
        let cache_enabled = !gpu.cache_disabled && cache_allowed;
        // Another queued request may have completed while this one compiled.

        if !request_is_current(doc, req, check.as_ref()) {
            return GpuAttempt::Cancelled;
        }
        if doc
            .unsupported_pages
            .lock()
            .map_or(true, |pages| pages.contains_key(&req.page))
        {
            return GpuAttempt::Fallback;
        }
        if cache_enabled && let Some(image) = gpu.cached_page(&key) {
            trace_gpu(&format!(
                "gpu: cache hit page {} {:?} -> {}x{} handle=0x{:x}",
                req.page, req.tile, image.width, image.height, image.handle
            ));
            return GpuAttempt::Rendered(SharedPage {
                handle: image.handle,
                width: image.width,
                height: image.height,
                mask: image.mask,
            });
        }
        let render_check = || request_is_current(doc, req, check.as_ref());
        let rendered = {
            let Some(renderer) = gpu.renderer.as_mut() else {
                return GpuAttempt::Fallback;
            };
            match (tint, req.tile) {
                (Some(tint), _) => {
                    let contrast = mask_key.expect("mask tint has a contrast snapshot");
                    renderer.render_page_masked_with_contrast_check_payloads(
                        &scene,
                        scale,
                        tint,
                        f32::from_bits(contrast.gamma),
                        f32::from_bits(contrast.gain),
                        &render_check,
                        payloads,
                    )
                }
                (None, Some(tile)) => {
                    let bounds = if key.image_settings & 12 == 8 {
                        Arc::new(scene.item_bounds())
                    } else {
                        tile_bounds(&doc, req.page, &scene)
                    };
                    if !render_check() {
                        return GpuAttempt::Cancelled;
                    }
                    renderer.render_tile_with_check_payloads(
                        &scene,
                        scale,
                        (tile.x, tile.y),
                        (tile.w, tile.h),
                        Some(&bounds),
                        &render_check,
                        payloads,
                    )
                }
                (None, None) => {
                    // A page too big for one vello scene is drawn in chunks: that
                    // needs its per-item bounds as well (D26).
                    let bounds = if key.image_settings & 12 == 8 {
                        Arc::new(scene.item_bounds())
                    } else {
                        tile_bounds(&doc, req.page, &scene)
                    };
                    if !render_check() {
                        return GpuAttempt::Cancelled;
                    }
                    renderer.render_page_with_check_payloads(
                        &scene,
                        scale,
                        Some(&bounds),
                        &render_check,
                        payloads,
                    )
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
        // These clocks already exist in the renderer; forwarding them only
        // when the opt-in pipeline trace is enabled adds no I/O on the paint
        // path. Chunked and masked renders have separate submission rules and
        // are deliberately not reported as this single-scene split.
        if timing.enabled()
            && let Some(renderer) = gpu.renderer.as_ref()
        {
            let stages = renderer.last_render_timings();
            if stages.prepare_ns != 0 {
                timing.record("gpu_renderer_prepare", u128::from(stages.prepare_ns));
                timing.record(
                    "gpu_renderer_encode_submit",
                    u128::from(stages.encode_submit_ns),
                );
                timing.record("gpu_renderer_wait", u128::from(stages.wait_ns));
            }
        }
        match rendered {
            Ok(image) => {
                gpu.last_use = Some(std::time::Instant::now());
                gpu.renders_since_release += 1;
                if !request_is_current(doc, req, check.as_ref()) {
                    return GpuAttempt::Cancelled;
                }
                if cache_enabled
                    && request_is_current(doc, req, check.as_ref())
                    && let Some(token) = gpu
                        .renderer
                        .as_ref()
                        .and_then(|renderer| renderer.page_token(&image))
                {
                    gpu.results.insert(key, CachedGpuPage { image, token });
                }
                gpu.pages += 1;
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
                GpuAttempt::Rendered(SharedPage {
                    handle: image.handle,
                    width: image.width,
                    height: image.height,
                    mask: image.mask,
                })
            }
            Err(error)
                if error.is::<kitab_render_gpu::RenderCancelled>()
                    || !request_is_current(doc, req, check.as_ref()) =>
            {
                GpuAttempt::Cancelled
            }
            Err(error) => {
                // `Unsupported::SoftMask` lands here (and so would a lost
                // device): the page is drawn on the CPU instead of failing.
                trace_gpu(&format!("gpu: page {} fell back ({error:#})", req.page));
                self.gpu_fallbacks.fetch_add(1, Ordering::Relaxed);
                GpuAttempt::Fallback
            }
        }
    }

    fn note_fallback(&self, reason: &str, check: &Wanted) -> GpuAttempt {
        if !check() {
            return GpuAttempt::Cancelled;
        }
        trace_gpu(&format!("gpu: page fell back ({reason})"));
        // A fallback is about to draw on the CPU. Counting it must never wait
        // for the GPU lock held by an in-flight GPU render.
        self.gpu_fallbacks.fetch_add(1, Ordering::Relaxed);
        GpuAttempt::Fallback
    }

    /// Route this request to the CPU by policy, without trying the GPU.
    fn note_cpu_preferred(&self, page: u32, check: &Wanted) -> GpuAttempt {
        if !check() {
            return GpuAttempt::Cancelled;
        }
        trace_gpu(&format!(
            "gpu: page {page} sent to the CPU by the automatic renderer policy"
        ));
        // The whole point of this route is not to participate in GPU work,
        // including waiting on its mutex for diagnostics.
        self.gpu_policy_skips.fetch_add(1, Ordering::Relaxed);
        GpuAttempt::Fallback
    }

    /// Pages the GPU drew, and pages it handed back to the CPU.
    pub fn gpu_counts(&self) -> (u64, u64) {
        let pages = self.gpu.lock().map(|gpu| gpu.pages).unwrap_or(0);
        (pages, self.gpu_fallbacks.load(Ordering::Relaxed))
    }

    /// Completed requests reused without encoding, rasterizing or allocating.
    pub fn gpu_cache_hits(&self) -> u64 {
        self.gpu.lock().map(|gpu| gpu.cache_hits).unwrap_or(0)
    }

    /// Whole pages deliberately sent to the CPU by [`RendererPolicy::Auto`].
    ///
    /// These do not appear in the fallback half of [`Self::gpu_counts`]:
    /// nothing failed, the CPU was predicted (and on D116 measured) faster.
    pub fn gpu_policy_skips(&self) -> u64 {
        self.gpu_policy_skips.load(Ordering::Relaxed)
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
    fn set_image_render_settings(&self, settings: ImageRenderSettings) {
        let options = image_options(settings);
        // Compare-exchange rather than `fetch_update`, whose newer spelling
        // (`try_update`) is not in the workspace's minimum Rust version.
        let mut old = self.image_settings.load(Ordering::Acquire);
        loop {
            if old & 15 == options {
                return;
            }
            let new = ((old & !15).wrapping_add(16)) | options;
            match self.image_settings.compare_exchange(
                old,
                new,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return,
                Err(actual) => old = actual,
            }
        }
    }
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
            password: password.map(str::to_owned),
            unsupported_pages: Mutex::new(HashMap::new()),
            annotated_pages,
            text: Mutex::new(HashMap::new()),
            scenes: Mutex::new(SceneCache::default()),
            scene_flights: scene_flight::FlightTable::default(),
            area_flights: scene_flight::FlightTable::default(),
            image_cache: self.image_cache_handle(),
            #[cfg(test)]
            compile_hook: None,
            #[cfg(test)]
            area_hook: None,
            tile_bounds: Mutex::new(HashMap::new()),
            gpu_bounds: Mutex::new(HashMap::new()),
        });
        // The GPU renderer is not warmed here: opening it costs ~0.7 s and
        // every caller of `open` would pay for it (tests included). The app
        // asks for it explicitly at startup (`RoutingEngine::warm_gpu`), and a
        // page request starts it if nobody has (decisions D20).
        Ok((self.insert(doc), info))
    }

    fn render(&self, doc: DocHandle, req: RenderRequest) -> Result<Option<Bitmap>, String> {
        self.render_when(doc, req, Arc::new(|| true))
    }

    fn render_when(
        &self,
        doc: DocHandle,
        req: RenderRequest,
        wanted: Wanted,
    ) -> Result<Option<Bitmap>, String> {
        let _render = RenderInFlight::new(&self.rendering);
        let image_settings = self.image_settings.load(Ordering::Acquire);
        let revision = Arc::clone(&self.image_settings);
        let check: Wanted =
            Arc::new(move || revision.load(Ordering::Acquire) == image_settings && wanted());
        kitab_pdf_scene::sampling::with_nearest(image_settings & 4 != 0, || {
            self.render_bitmap(doc, req, &check)
        })
    }

    fn rendering(&self) -> bool {
        self.rendering.load(Ordering::Relaxed) > 0
    }

    fn set_generation(&self, doc: DocHandle, generation: u64) {
        if let Some(doc) = self.doc(doc) {
            // UI updates are queued on background workers and may arrive out of order.
            doc.generation.fetch_max(generation, Ordering::Relaxed);
        }
    }

    /// GPU first, CPU when the GPU cannot draw this page (decisions D20).
    fn render_shared(
        &self,
        doc: DocHandle,
        req: RenderRequest,
    ) -> Result<Option<Rendered>, String> {
        self.render_shared_when(doc, req, Arc::new(|| true))
    }

    fn render_shared_when(
        &self,
        doc: DocHandle,
        req: RenderRequest,
        wanted: Wanted,
    ) -> Result<Option<Rendered>, String> {
        let _render = RenderInFlight::new(&self.rendering);
        if !wanted() {
            return Ok(None);
        }
        let Some(document) = self.doc(doc) else {
            return Err("document is closed".to_string());
        };
        let image_settings = self.image_settings.load(Ordering::Acquire);
        let revision = Arc::clone(&self.image_settings);
        let request = req.clone();
        let check: Wanted = Arc::new(move || {
            revision.load(Ordering::Acquire) == image_settings
                && request_is_current(&document, &request, wanted.as_ref())
        });
        if !check() {
            return Ok(None);
        }
        if self.renderer_policy() == RendererPolicy::Cpu {
            return kitab_pdf_scene::sampling::with_nearest(image_settings & 4 != 0, || {
                self.render_bitmap(doc, req, &check)
                    .map(|rendered| rendered.map(Rendered::Bytes))
            });
        }
        kitab_pdf_scene::sampling::with_nearest(image_settings & 4 != 0, || {
            match self.render_on_gpu(doc, &req, &check) {
                GpuAttempt::Rendered(shared) if check() => Ok(Some(Rendered::Shared(shared))),
                GpuAttempt::Rendered(_) | GpuAttempt::Cancelled => Ok(None),
                GpuAttempt::Fallback => self
                    .render_bitmap(doc, req, &check)
                    .map(|rendered| rendered.map(Rendered::Bytes)),
            }
        })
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

    fn note_text(&self, doc: DocHandle, from: u32, link: &Link, mark: &str, max: usize) -> String {
        let LinkTarget::Page { page, y } = &link.target else {
            return String::new();
        };
        let Some(doc) = self.doc(doc) else {
            return String::new();
        };
        let excluded = page_links(&doc.pdf, from as usize)
            .unwrap_or_default()
            .iter()
            .any(|candidate| {
                !candidate.note_candidate
                    && candidate.x == link.rect.x
                    && candidate.y == link.rect.y
                    && candidate.w == link.rect.w
                    && candidate.h == link.rect.h
                    && candidate.target == LinkRef::Page(*page, *y)
            });
        if excluded {
            return String::new();
        }
        let chars = page_chars(&doc, *page);
        kitab_core::notes::pdf_note_text(&chars, *y, Some(mark), max)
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
        Some(
            chars
                .chunk_by(|a, b| a.line == b.line)
                .map(line_text)
                .filter(|s| !s.trim().is_empty())
                .collect::<Vec<_>>()
                .join("\n"),
        )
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
            // Drop this document's share of the shared image cache now, so a closed
            // book does not keep its page images resident until the LRU evicts them.
            document.image_cache.release();
        }
        // Never hold docs and gpu together: a render resolves its document
        // before taking gpu, and the reaper takes only gpu.
        if let Ok(mut gpu) = self.gpu.lock() {
            gpu.results.remove_doc(doc);
        }
    }
}

/// Page dimensions and the clockwise page-space rotation, before device scaling.
fn rotated_page(
    scene: &kitab_pdf_scene::PageScene,
    rotation: u16,
) -> (f64, f64, kitab_pdf_scene::kurbo::Affine) {
    use kitab_pdf_scene::kurbo::Affine;
    let (width, height) = (f64::from(scene.width), f64::from(scene.height));
    match rotation % 360 {
        90 => (
            height,
            width,
            Affine::new([0.0, 1.0, -1.0, 0.0, height, 0.0]),
        ),
        180 => (
            width,
            height,
            Affine::new([-1.0, 0.0, 0.0, -1.0, width, height]),
        ),
        270 => (
            height,
            width,
            Affine::new([0.0, -1.0, 1.0, 0.0, 0.0, width]),
        ),
        _ => (width, height, Affine::IDENTITY),
    }
}

/// Render exactly the requested device-pixel rectangle of a rotated page.
fn render_tile_bitmap(
    scene: &Arc<kitab_pdf_scene::PageScene>,
    scale: f64,
    rotation: u16,
    tile: kitab_core::TilePx,
    image_cache: &ImagePixmapCache,
    index: Option<&kitab_pdf_scene::SceneIndex>,
) -> Result<Bitmap, String> {
    let bitmap = render_tile_bitmap_when(scene, scale, rotation, tile, image_cache, index, None)?;
    bitmap.ok_or_else(|| "an uncancelled tile render produced no bitmap".to_string())
}

fn render_tile_bitmap_when(
    scene: &Arc<kitab_pdf_scene::PageScene>,
    scale: f64,
    rotation: u16,
    tile: kitab_core::TilePx,
    image_cache: &ImagePixmapCache,
    index: Option<&kitab_pdf_scene::SceneIndex>,
    wanted: Option<&(dyn Fn() -> bool + Sync)>,
) -> Result<Option<Bitmap>, String> {
    use kitab_pdf_scene::kurbo::Affine;
    if wanted.is_some_and(|wanted| !wanted()) {
        return Ok(None);
    }
    let width = u16::try_from(tile.w).ok().filter(|width| *width > 0);
    let height = u16::try_from(tile.h).ok().filter(|height| *height > 0);
    let (Some(width), Some(height)) = (width, height) else {
        return Err("tile dimensions must be between 1 and 65535 pixels".to_string());
    };
    let (_, _, rotate) = rotated_page(scene, rotation);
    let base =
        Affine::translate((-f64::from(tile.x), -f64::from(tile.y))) * Affine::scale(scale) * rotate;
    let options = SceneOptions {
        scale,
        white_background: true,
    };
    let pixmap = if let Some(index) = index {
        render_with_transform_indexed_cached_when(
            scene,
            &options,
            width,
            height,
            base,
            Some(image_cache),
            index,
            wanted,
        )
    } else {
        render_with_transform_cached_when(
            scene,
            &options,
            width,
            height,
            base,
            Some(image_cache),
            wanted,
        )
    };
    Ok(pixmap.map(into_bitmap))
}

/// Whether a page carries annotations whose appearance hayro does not draw.
///
/// Only annotations with an appearance dictionary matter: their appearance streams are
/// not part of the page content and MuPDF has to composite them. An annotation without
/// `/AP` (links, CAD-exported `Square` placeholders carrying hidden SHX text, ...) has
/// nothing for MuPDF to draw; sending the page there would instead make it synthesize a
/// default border around the annotation rectangle, which is not part of the page. Widget
/// annotations keep going through the fallback even when `/AP` is missing because forms
/// need their generated field appearance.
fn has_annotation_appearance(raw: &kitab_pdf_scene::hayro_syntax::object::Dict<'_>) -> bool {
    use kitab_pdf_scene::hayro_syntax::object::{Array, Dict, Name};

    let Some(annots) = raw.get::<Array<'_>>(b"Annots") else {
        return false;
    };
    annots.iter::<Dict<'_>>().any(|annot| {
        let subtype = annot
            .get::<Name<'_>>(b"Subtype")
            .map(|name| name.as_str().to_owned());
        subtype.as_deref() == Some("Widget") || annot.get::<Dict<'_>>(b"AP").is_some()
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
    /// Retain the metadata supplement across fixed-layout relayout requests.
    Pdf { labels: Option<Vec<String>> },
    /// Everything else (EPUB, XPS, writing, forms, ...).
    Fallback,
}

struct FallbackDoc {
    path: PathBuf,
    handle: DocHandle,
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
    fallback_docs: Mutex<HashMap<DocHandle, FallbackDoc>>,
    /// PDFs opened with "keep files unlocked": their on-demand fallback handles
    /// must also parse a released byte snapshot rather than hold the file.
    released_docs: Mutex<HashSet<DocHandle>>,
}

impl<F: DocEngine> RoutingEngine<F> {
    /// Wrap a PDF engine and the engine that handles every other format.
    pub fn new(pdf: PdfSceneEngine, fallback: F) -> Self {
        Self {
            pdf,
            fallback,
            owners: Mutex::new(HashMap::new()),
            fallback_docs: Mutex::new(HashMap::new()),
            released_docs: Mutex::new(HashSet::new()),
        }
    }

    /// Start opening the GPU renderer while the shell is still painting.
    ///
    /// The device costs ~0.7 s to open (decisions D20), so it is started here at
    /// startup instead of in front of somebody's first page.
    pub fn warm_gpu(&self) {
        self.pdf.warm_gpu_in_background();
    }

    /// Open the PDF GPU renderer synchronously (probes and tests that need a
    /// deterministic ready renderer; the app uses [`Self::warm_gpu`]).
    pub fn warm_gpu_now(&self) {
        self.pdf.warm_gpu();
    }

    /// Which PDF rasterizer policy this router follows.
    pub fn renderer_policy(&self) -> RendererPolicy {
        self.pdf.renderer_policy()
    }

    /// Override the PDF rasterizer policy (for example from a preference or
    /// a benchmark); see [`RendererPolicy`].
    pub fn set_renderer_policy(&self, policy: RendererPolicy) {
        self.pdf.set_renderer_policy(policy);
    }

    /// GPU-rendered pages and GPU fallbacks for this router's PDF engine.
    pub fn gpu_counts(&self) -> (u64, u64) {
        self.pdf.gpu_counts()
    }

    /// Whole pages routed to the CPU by the automatic policy on this router.
    pub fn gpu_policy_skips(&self) -> u64 {
        self.pdf.gpu_policy_skips()
    }

    /// Cached GPU pages returned without drawing on this router.
    pub fn gpu_cache_hits(&self) -> u64 {
        self.pdf.gpu_cache_hits()
    }

    /// The fallback engine's handle for the PDF behind `doc`, opened on first use.
    ///
    /// Pages that need appearances hayro cannot draw (annotations, decisions D14) are
    /// rendered by the fallback engine instead, so the reader never shows a page without
    /// its form fields.
    fn fallback_for(&self, doc: DocHandle) -> Option<DocHandle> {
        let document = self.pdf.doc(doc)?;
        let mut docs = self.fallback_docs.lock().ok()?;
        if document.closed.load(Ordering::Acquire) {
            return None;
        }
        if let Some(entry) = docs.get(&doc) {
            return Some(entry.handle);
        }
        let released = self
            .released_docs
            .lock()
            .ok()
            .is_some_and(|docs| docs.contains(&doc));
        let opened = if released {
            self.fallback.open_styled_released(
                &document.path,
                document.password.as_deref(),
                kitab_core::BookStyle::DEFAULT,
                true,
            )
        } else {
            self.fallback
                .open(&document.path, document.password.as_deref())
        };
        let (handle, _info) = opened.ok()?;
        if document.closed.load(Ordering::Acquire) {
            drop(docs);
            self.fallback.close(handle);
            return None;
        }
        docs.insert(
            doc,
            FallbackDoc {
                path: document.path.clone(),
                handle,
            },
        );
        Some(handle)
    }

    fn render_fallback_when(
        &self,
        doc: DocHandle,
        req: RenderRequest,
        wanted: Wanted,
    ) -> Result<Option<Bitmap>, String> {
        if !wanted() {
            return Ok(None);
        }
        let Some(handle) = self.fallback_for(doc) else {
            return if wanted() {
                Err(format!(
                    "cannot open fallback renderer for page {}",
                    req.page + 1
                ))
            } else {
                Ok(None)
            };
        };
        if !wanted() {
            return Ok(None);
        }
        trace_gpu(&format!(
            "fallback page={} reason={:?}",
            req.page,
            self.pdf.fallback_reason(doc, req.page)
        ));
        let result = self.fallback.render_when(handle, req, Arc::clone(&wanted));
        if wanted() { result } else { Ok(None) }
    }

    fn render_shared_fallback_when(
        &self,
        doc: DocHandle,
        req: RenderRequest,
        wanted: Wanted,
    ) -> Result<Option<Rendered>, String> {
        if !wanted() {
            return Ok(None);
        }
        let Some(handle) = self.fallback_for(doc) else {
            return if wanted() {
                Err(format!(
                    "cannot open fallback renderer for page {}",
                    req.page + 1
                ))
            } else {
                Ok(None)
            };
        };
        if !wanted() {
            return Ok(None);
        }
        trace_gpu(&format!(
            "fallback shared page={} reason={:?}",
            req.page,
            self.pdf.fallback_reason(doc, req.page)
        ));
        let result = self
            .fallback
            .render_shared_when(handle, req, Arc::clone(&wanted));
        if wanted() { result } else { Ok(None) }
    }

    /// Close the fallback handle kept for `path`, if there is one.
    ///
    /// Writing a PDF (`write_marks`, a page tool, printing) rewrites the very file that
    /// handle has open, which Windows refuses (`ERROR_SHARING_VIOLATION`); the handle opens
    /// again on the next annotation read (D29).
    fn close_fallback(&self, path: &Path) {
        let handles = self
            .fallback_docs
            .lock()
            .ok()
            .map(|mut docs| {
                let keys = docs
                    .iter()
                    .filter_map(|(doc, entry)| (entry.path == path).then_some(*doc))
                    .collect::<Vec<_>>();
                keys.into_iter()
                    .filter_map(|doc| docs.remove(&doc).map(|entry| entry.handle))
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        for handle in handles {
            self.fallback.close(handle);
        }
    }

    fn close_fallback_doc(&self, doc: DocHandle) {
        let entry = self
            .fallback_docs
            .lock()
            .ok()
            .and_then(|mut docs| docs.remove(&doc));
        if let Some(entry) = entry {
            self.fallback.close(entry.handle);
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
            .and_then(|owners| {
                owners
                    .get(&handle)
                    .map(|owner| matches!(owner, Owner::Pdf { .. }))
            })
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

/// Outline targets within a document this engine draws itself: page numbers
/// beyond our page count (MuPDF repaired the file differently, say) become
/// title-only entries, the same as the original reader drops out-of-range
/// targets in `kitab-mupdf/src/doc.rs` (`load_outline`).
///
/// MuPDF's outline tree is at most `MAX_OUTLINE_DEPTH` (64) levels deep, so
/// this recursion is bounded.
fn clamp_outline(mut items: Vec<OutlineItem>, page_count: u32) -> Vec<OutlineItem> {
    for item in &mut items {
        if item.page.is_some_and(|page| page >= page_count) {
            item.page = None;
        }
        let children = std::mem::take(&mut item.children);
        item.children = clamp_outline(children, page_count);
    }
    items
}

impl<F: DocEngine> DocEngine for RoutingEngine<F> {
    fn set_image_render_settings(&self, settings: ImageRenderSettings) {
        self.pdf.set_image_render_settings(settings);
        self.fallback.set_image_render_settings(settings);
    }
    fn open(&self, path: &Path, password: Option<&str>) -> Result<(DocHandle, DocInfo), OpenError> {
        if is_pdf_path(path) {
            let (handle, mut info) = self.pdf.open(path, password)?;
            // hayro doesn't read outlines or page labels. The original reader takes them
            // from MuPDF: open the file once with the fallback engine, keep its outline
            // (targets clamped to our page count), and close the handle again — pages are
            // still drawn by hayro/GPU. A metadata failure never blocks the PDF itself.
            if let Ok((meta, meta_info)) = self.fallback.open(path, password) {
                self.fallback.close(meta);
                info.outline = clamp_outline(meta_info.outline, info.page_count);
                info.page_labels = meta_info.page_labels.filter(|labels| {
                    labels.len() == info.page_count as usize
                        && meta_info.page_count == info.page_count
                });
            }
            let handle = Self::pdf_handle(handle);
            self.remember(
                handle,
                Owner::Pdf {
                    labels: info.page_labels.clone(),
                },
            );
            Ok((handle, info))
        } else {
            let (handle, info) = self.fallback.open(path, password)?;
            self.remember(handle, Owner::Fallback);
            Ok((handle, info))
        }
    }

    fn render(&self, doc: DocHandle, req: RenderRequest) -> Result<Option<Bitmap>, String> {
        self.render_when(doc, req, Arc::new(|| true))
    }

    fn render_when(
        &self,
        doc: DocHandle,
        req: RenderRequest,
        wanted: Wanted,
    ) -> Result<Option<Bitmap>, String> {
        let outer_wanted = wanted;
        if !outer_wanted() {
            return Ok(None);
        }
        if !self.is_pdf(doc) {
            return self.fallback.render_when(doc, req, outer_wanted);
        }
        let pdf_handle = Self::strip_pdf_bit(doc);
        let Some(document) = self.pdf.doc(pdf_handle) else {
            return Ok(None);
        };
        let document_wanted: Wanted = {
            let document = Arc::clone(&document);
            let outer_wanted = Arc::clone(&outer_wanted);
            Arc::new(move || request_is_current(&document, &req, outer_wanted.as_ref()))
        };
        if !document_wanted() {
            return Ok(None);
        }
        if self.pdf.fallback_reason(pdf_handle, req.page).is_some() {
            return self.render_fallback_when(pdf_handle, req, document_wanted);
        }
        let result = self
            .pdf
            .render_when(pdf_handle, req, Arc::clone(&document_wanted));
        if !document_wanted() {
            return Ok(None);
        }
        if result.is_err() && self.pdf.fallback_reason(pdf_handle, req.page).is_some() {
            self.render_fallback_when(pdf_handle, req, document_wanted)
        } else {
            result
        }
    }

    fn render_print_when(
        &self,
        doc: DocHandle,
        req: RenderRequest,
        wanted: Wanted,
    ) -> Result<Option<Bitmap>, String> {
        if !wanted() {
            return Ok(None);
        }
        if !self.is_pdf(doc) {
            return self.fallback.render_print_when(doc, req, wanted);
        }

        let pdf_handle = Self::strip_pdf_bit(doc);
        let Some(document) = self.pdf.doc(pdf_handle) else {
            return Ok(None);
        };
        let document_wanted: Wanted =
            Arc::new(move || !document.closed.load(Ordering::Acquire) && wanted());
        if !document_wanted() {
            return Ok(None);
        }
        let handle = self.fallback_for(pdf_handle);
        if !document_wanted() {
            return Ok(None);
        }
        let handle = handle.ok_or("cannot open fallback renderer for printing")?;
        let result = self
            .fallback
            .render_print_when(handle, req, Arc::clone(&document_wanted));
        if document_wanted() { result } else { Ok(None) }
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
        if !self.is_pdf(doc) {
            return self
                .fallback
                .export_print_pdf_when(doc, plan, grayscale, out, wanted);
        }
        let pdf_handle = Self::strip_pdf_bit(doc);
        let Some(document) = self.pdf.doc(pdf_handle) else {
            return Ok(false);
        };
        let document_wanted: Wanted =
            Arc::new(move || !document.closed.load(Ordering::Acquire) && wanted());
        if !document_wanted() {
            return Ok(false);
        }
        let handle = self.fallback_for(pdf_handle);
        if !document_wanted() {
            return Ok(false);
        }
        let handle = handle.ok_or("cannot open fallback engine for vector PDF export")?;
        // The fallback handle owns live form edits. Never close/reopen it here.
        self.fallback
            .export_print_pdf_when(handle, plan, grayscale, out, document_wanted)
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
        self.render_shared_when(doc, req, Arc::new(|| true))
    }

    fn render_shared_when(
        &self,
        doc: DocHandle,
        req: RenderRequest,
        wanted: Wanted,
    ) -> Result<Option<Rendered>, String> {
        let outer_wanted = wanted;
        if !outer_wanted() {
            return Ok(None);
        }
        if !self.is_pdf(doc) {
            return self.fallback.render_shared_when(doc, req, outer_wanted);
        }
        let pdf_handle = Self::strip_pdf_bit(doc);
        let Some(document) = self.pdf.doc(pdf_handle) else {
            return Ok(None);
        };
        let document_wanted: Wanted = {
            let document = Arc::clone(&document);
            let outer_wanted = Arc::clone(&outer_wanted);
            Arc::new(move || request_is_current(&document, &req, outer_wanted.as_ref()))
        };
        if !document_wanted() {
            return Ok(None);
        }
        if self.pdf.fallback_reason(pdf_handle, req.page).is_some() {
            return self.render_shared_fallback_when(pdf_handle, req, document_wanted);
        }
        let result = self
            .pdf
            .render_shared_when(pdf_handle, req, Arc::clone(&document_wanted));
        if !document_wanted() {
            return Ok(None);
        }
        if result.is_err() && self.pdf.fallback_reason(pdf_handle, req.page).is_some() {
            self.render_shared_fallback_when(pdf_handle, req, document_wanted)
        } else {
            result
        }
    }

    fn links(&self, doc: DocHandle, page: u32) -> Vec<Link> {
        if self.is_pdf(doc) {
            self.pdf.links(Self::strip_pdf_bit(doc), page)
        } else {
            self.fallback.links(doc, page)
        }
    }

    fn note_text(&self, doc: DocHandle, from: u32, link: &Link, mark: &str, max: usize) -> String {
        if self.is_pdf(doc) {
            self.pdf
                .note_text(Self::strip_pdf_bit(doc), from, link, mark, max)
        } else {
            self.fallback.note_text(doc, from, link, mark, max)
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
            let mut info = self.pdf.relayout(Self::strip_pdf_bit(doc), layout)?;
            if let Ok(owners) = self.owners.lock()
                && let Some(Owner::Pdf { labels }) = owners.get(&doc)
            {
                info.page_labels.clone_from(labels);
            }
            Ok(info)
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

    fn open_styled_released(
        &self,
        path: &Path,
        password: Option<&str>,
        style: kitab_core::BookStyle,
        release_file: bool,
    ) -> Result<(DocHandle, DocInfo), OpenError> {
        if is_pdf_path(path) {
            // The scene engine already reads a PDF into memory. Remember the
            // choice so a lazily opened MuPDF fallback uses a released snapshot
            // for form pages while the rest of the document stays on hayro/GPU.
            let result = self.open(path, password)?;
            if release_file && let Ok(mut docs) = self.released_docs.lock() {
                // Fallback lookup receives the PDF engine's stripped handle,
                // not the router's PDF-flagged public handle. Remember the
                // same key here or every lazy fallback reopens the live file.
                docs.insert(Self::strip_pdf_bit(result.0));
            }
            return Ok(result);
        }
        let (handle, info) =
            self.fallback
                .open_styled_released(path, password, style, release_file)?;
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
        self.close_fallback_doc(pdf_handle);
    }

    fn close(&self, doc: DocHandle) {
        if self.is_pdf(doc) {
            let pdf_handle = Self::strip_pdf_bit(doc);
            self.pdf.close(pdf_handle);
            self.close_fallback_doc(pdf_handle);
            if let Ok(mut docs) = self.released_docs.lock() {
                docs.remove(&doc);
                docs.remove(&pdf_handle);
            }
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
    let chars: Vec<TextChar> = match reading_chars(&doc.pdf, page as usize) {
        Ok(glyphs) => glyphs.iter().map(glyph_char).collect(),
        Err(_) => Vec::new(),
    };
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
        vertical: glyph.vertical,
    }
}

fn line_text(chars: &[TextChar]) -> String {
    chars.iter().map(|c| c.ch).collect()
}

/// Normalize each source character separately so ligatures, accents and case
/// expansion never shift the highlight to a neighbouring character.
fn push_search_char(out: &mut String, ch: char, options: FindOptions) {
    unicode_normalization::char::decompose_compatible(ch, |c| {
        if c.is_whitespace() {
            if !out.ends_with(' ') {
                out.push(' ');
            }
        } else if options.ignore_diacritics && ('\u{0300}'..='\u{036f}').contains(&c) {
            return;
        } else if options.match_case {
            out.push(c);
        } else {
            out.extend(c.to_lowercase());
        }
    });
}

fn find_on_page(doc: &Doc, page: u32, query: &str, options: FindOptions) -> Vec<FindHit> {
    if query.is_empty() {
        return Vec::new();
    }
    let mut needle = String::new();
    for ch in query.trim().chars() {
        push_search_char(&mut needle, ch, options);
    }
    if needle.is_empty() {
        return Vec::new();
    }
    let chars = page_chars(doc, page);
    let word = |ch: char| ch.is_alphanumeric() || ch == '_';
    let mut hits = Vec::new();
    let mut haystack = String::new();
    let mut offsets = Vec::new();
    for line in chars.chunk_by(|a, b| a.line == b.line) {
        haystack.clear();
        offsets.clear();
        for c in line {
            offsets.push(haystack.len());
            push_search_char(&mut haystack, c.ch, options);
        }
        offsets.push(haystack.len());
        for (start, _) in haystack.match_indices(&needle) {
            let end = start + needle.len();
            let first = offsets.partition_point(|&n| n <= start) - 1;
            let after = offsets.partition_point(|&n| n <= end) - 1;
            if offsets[first] != start
                || offsets[after] != end
                || haystack[end..].starts_with(|c: char| ('\u{0300}'..='\u{036f}').contains(&c))
            {
                continue;
            }
            if options.whole_word
                && ((word(line[first].ch) && first > 0 && word(line[first - 1].ch))
                    || (word(line[after - 1].ch) && line.get(after).is_some_and(|c| word(c.ch))))
            {
                continue;
            }
            hits.push(FindHit {
                page,
                quads: line[first..after].iter().map(|c| c.rect).collect(),
                context: line_text(line),
            });
        }
    }
    hits
}

/// A few compiled pages kept around, oldest evicted first.
///
/// A scene for a text page is a few thousand paths, so this is bounded by count rather than
/// bytes; four pages covers the visible row plus the neighbours a scroll touches. Image-heavy
/// pages are bounded by their pixels too, because a full-resolution scan is 108 MB of RGBA
/// (D38), so one deep-zoom page can take the whole budget.
struct CachedScene {
    scene: Arc<kitab_pdf_scene::PageScene>,
    info: SceneInfo,
}

#[derive(Default)]
struct SceneCache {
    pages: HashMap<u32, CachedScene>,
    order: Vec<u32>,
    image_bytes: usize,
    image_settings: u64,
    area: AreaCache,
}

const SCENE_CACHE_PAGES: usize = 4;
/// Image pixels kept across the scene cache. A full-resolution scan is ~108 MB and a
/// two-page spread keeps two of them alive; with the old 160 MB budget the two pages
/// evicted each other on every tile request and each recompiled the 4k scan (~80 ms).
/// Two full-resolution pages plus one preview fit in 256 MB, while four preview scans
/// still do (D38, D40).
const SCENE_CACHE_IMAGE_BYTES: usize = 256 << 20;

impl SceneCache {
    fn touch(&mut self, page: u32) {
        self.order.retain(|entry| *entry != page);
        self.order.push(page);
    }

    fn insert(&mut self, page: u32, scene: Arc<kitab_pdf_scene::PageScene>, info: SceneInfo) {
        self.area.remove_page(page);
        if let Some(old) = self.pages.remove(&page) {
            self.image_bytes = self.image_bytes.saturating_sub(old.info.image_bytes);
            self.order.retain(|entry| *entry != page);
        }
        self.image_bytes = self.image_bytes.saturating_add(info.image_bytes);
        self.pages.insert(page, CachedScene { scene, info });
        self.order.push(page);
        while self.order.len() > SCENE_CACHE_PAGES
            || (self.image_bytes > SCENE_CACHE_IMAGE_BYTES && self.order.len() > 1)
        {
            let oldest = self.order.remove(0);
            self.area.remove_page(oldest);
            if let Some(old) = self.pages.remove(&oldest) {
                self.image_bytes = self.image_bytes.saturating_sub(old.info.image_bytes);
            }
        }
    }
}

/// Whether the compiled scene holds raster pixels. `SceneInfo::scaled_images`
/// only counts images decoded below source resolution, so use the recorded
/// image byte total instead: zero means every item is vector/colour only.
/// This reads the metadata of the exact cached scene the caller holds; on a
/// missing/evicted entry it returns conservatively `true` and leaves rendering
/// on the established GPU-first route.
fn scene_has_images(doc: &Doc, page: u32, scene: &Arc<kitab_pdf_scene::PageScene>) -> bool {
    let Ok(cache) = doc.scenes.lock() else {
        return true;
    };
    match cache.pages.get(&page) {
        Some(cached) if Arc::ptr_eq(&cached.scene, scene) => cached.info.image_bytes != 0,
        _ => true,
    }
}

/// Per-item bounds of one page for the unchanged GPU tile/chunk path.
fn tile_bounds(
    doc: &Doc,
    page: u32,
    scene: &Arc<kitab_pdf_scene::PageScene>,
) -> Arc<Vec<Option<kitab_pdf_scene::kurbo::Rect>>> {
    const TILE_BOUNDS_MIN_ITEMS: usize = 20_000;
    if scene.items.len() < TILE_BOUNDS_MIN_ITEMS {
        return Arc::new(Vec::new());
    }
    if let Ok(cache) = doc.gpu_bounds.lock()
        && let Some((source, bounds)) = cache.get(&page)
        && source.ptr_eq(&Arc::downgrade(scene))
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
    if let Ok(mut cache) = doc.gpu_bounds.lock() {
        if cache.len() > SCENE_CACHE_PAGES {
            cache.clear();
        }
        cache.insert(page, (Arc::downgrade(scene), Arc::clone(&bounds)));
    }
    bounds
}

/// Spatial index of one page for CPU fallback tiles, computed on the first
/// tile request and reused while its compiled scene is alive.
fn tile_index(
    doc: &Doc,
    page: u32,
    scene: &Arc<kitab_pdf_scene::PageScene>,
) -> Option<Arc<kitab_render_gpu::scene::SceneIndex>> {
    const TILE_BOUNDS_MIN_ITEMS: usize = 20_000;
    if scene.items.len() < TILE_BOUNDS_MIN_ITEMS {
        return None;
    }
    if let Ok(cache) = doc.tile_bounds.lock()
        && let Some((source, bounds)) = cache.get(&page)
        && source.ptr_eq(&Arc::downgrade(scene))
    {
        return Some(Arc::clone(bounds));
    }
    let started = std::time::Instant::now();
    let index = Arc::new(kitab_render_gpu::scene::SceneIndex::new(scene));
    trace_gpu(&format!(
        "gpu: page {page} spatial index of {} items in {} ms",
        scene.items.len(),
        started.elapsed().as_millis()
    ));
    if let Ok(mut cache) = doc.tile_bounds.lock() {
        if cache.len() > SCENE_CACHE_PAGES {
            cache.clear();
        }
        cache.insert(page, (Arc::downgrade(scene), Arc::clone(&index)));
    }
    Some(index)
}

fn image_options(settings: ImageRenderSettings) -> u64 {
    let decode = match settings.decode {
        ImageDecodeQuality::Automatic => 0,
        ImageDecodeQuality::High => 1,
        ImageDecodeQuality::Full => 2,
    };
    decode
        | match settings.scaling {
            ImageScaling::Bilinear => 0,
            ImageScaling::Nearest => 4,
            ImageScaling::Area => 8,
        }
}

fn image_detail(detail: f32, image_settings: u64) -> f32 {
    match image_settings & 3 {
        1 => detail * 2.0,
        2 => f32::INFINITY,
        _ => detail,
    }
}

/// Round image detail up to the next power-of-two tier.
///
/// Nearby zoom steps share a compiled scene, while small stand-ins and deep zooms can
/// request their own resolution instead of being clamped to a fixed 2x..8x range.
fn scene_detail(scale: f32) -> f32 {
    DEFAULT_DETAIL * 2.0_f32.powf((scale.max(0.01) / DEFAULT_DETAIL).log2().ceil())
}

#[cfg(test)]
fn compiled_scene(
    doc: &Doc,
    page: u32,
    detail: f32,
) -> Result<Arc<kitab_pdf_scene::PageScene>, String> {
    compiled_scene_when(doc, page, detail, &|| true)?
        .ok_or_else(|| "an unconditional scene compilation was cancelled".to_string())
}

#[cfg(test)]
fn compiled_scene_when(
    doc: &Doc,
    page: u32,
    detail: f32,
    check: &kitab_render_gpu::RenderCheck<'_>,
) -> Result<Option<Arc<kitab_pdf_scene::PageScene>>, String> {
    compiled_scene_with_settings_when(doc, page, detail, 0, check)
}

fn compiled_scene_with_settings_when(
    doc: &Doc,
    page: u32,
    detail: f32,
    image_settings: u64,
    check: &kitab_render_gpu::RenderCheck<'_>,
) -> Result<Option<Arc<kitab_pdf_scene::PageScene>>, String> {
    if !check() {
        return Ok(None);
    }
    let mut timing =
        pipeline_trace::Trace::new("scene", doc, page, image_settings, f64::from(detail));
    // Keep the lock through compilation: simultaneous tiles must share one decode,
    // and a late low-detail request must never overwrite an upgraded scene.
    let mut cache = timing
        .measure("scene_lock_wait", || doc.scenes.lock())
        .map_err(|_| "scene cache lock is poisoned".to_string())?;
    if !check() {
        return Ok(None);
    }
    if cache.image_settings != image_settings {
        *cache = SceneCache {
            image_settings,
            ..SceneCache::default()
        };
        doc.tile_bounds
            .lock()
            .map_err(|_| "tile bounds lock is poisoned".to_string())?
            .clear();
        doc.unsupported_pages
            .lock()
            .map_err(|_| "page diagnostics lock is poisoned".to_string())?
            .clear();
    }
    let detail = image_detail(detail, image_settings);
    if let Some(reason) = doc
        .unsupported_pages
        .lock()
        .map_err(|_| "page diagnostics lock is poisoned".to_string())?
        .get(&page)
        .copied()
    {
        return Err(format!("native PDF page requires fallback: {reason}"));
    }
    if let Some(cached) = cache.pages.get(&page)
        && (cached.info.scaled_images == 0 || cached.info.detail >= detail)
    {
        let scene = cached.scene.clone();
        cache.touch(page);
        return Ok(Some(scene));
    }
    let started = std::time::Instant::now();
    let compiled = timing
        .measure("compile", || {
            compile_page_at_when(&doc.pdf, page as usize, detail, check)
        })
        .map_err(|error| error.to_string())?;
    let Some((scene, skipped, info)) = compiled else {
        return Ok(None);
    };
    if !check() {
        return Ok(None);
    }
    if let Some(reason) = info
        .diagnostics
        .fallback_reason()
        .or_else(|| (skipped != 0).then_some("unsupported drawing operation"))
    {
        doc.unsupported_pages
            .lock()
            .map_err(|_| "page diagnostics lock is poisoned".to_string())?
            .insert(page, reason);
        trace_gpu(&format!(
            "compile page={page} rejected reason={reason} skipped={skipped} diagnostics={:?}",
            info.diagnostics
        ));
        return if check() {
            Err(format!("native PDF page requires fallback: {reason}"))
        } else {
            Ok(None)
        };
    }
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
            let _ = writeln!(
                file,
                "compile page={page} detail={detail:.2} images={} in {elapsed:?}",
                info.scaled_images
            );
        }
    }
    let scene = Arc::new(scene);
    // The cache carries the settings revision, so a request overtaken immediately
    // after this check can never make its scene reusable under newer settings.
    if !check() {
        return Ok(None);
    }
    cache.insert(page, scene.clone(), info);
    Ok(check().then_some(scene))
}
/// Whole-page stand-ins stay within both the pixel budget and the renderer's edge limit.
/// Sharp tiles keep their requested scale and only their own dimensions count.
const MAX_PAGE_PIXELS: f64 = 24_000_000.0;
const MAX_PAGE_EDGE: u32 = 8192;

fn within_page_budget(width: f64, height: f64) -> bool {
    width <= f64::from(MAX_PAGE_EDGE)
        && height <= f64::from(MAX_PAGE_EDGE)
        && width * height <= MAX_PAGE_PIXELS
}

/// Scale and exact output dimensions for a whole-page stand-in.
fn page_render_size(width: f64, height: f64, scale: f64) -> (f64, u16, u16) {
    let mut scale = scale
        .min(f64::from(MAX_PAGE_EDGE) / width)
        .min(f64::from(MAX_PAGE_EDGE) / height)
        .min((MAX_PAGE_PIXELS / (width * height)).sqrt());
    loop {
        let pixels_w = (width * scale).round().max(1.0) as u16;
        let pixels_h = (height * scale).round().max(1.0) as u16;
        if within_page_budget(f64::from(pixels_w), f64::from(pixels_h)) {
            return (scale, pixels_w, pixels_h);
        }
        // Rounding each edge can add a few pixels beyond the area limit. Reduce
        // the longer edge by one and derive a uniform scale before allocating.
        scale = if pixels_w >= pixels_h {
            f64::from(pixels_w - 1) / width
        } else {
            f64::from(pixels_h - 1) / height
        };
    }
}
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

fn render_page_bitmap(
    scene: &Arc<kitab_pdf_scene::PageScene>,
    scale: f64,
    rotation: u16,
    image_cache: &ImagePixmapCache,
) -> Bitmap {
    render_page_bitmap_when(scene, scale, rotation, image_cache, None)
        .expect("an uncancelled page render produces a bitmap")
}

fn render_page_bitmap_when(
    scene: &Arc<kitab_pdf_scene::PageScene>,
    scale: f64,
    rotation: u16,
    image_cache: &ImagePixmapCache,
    wanted: Option<&(dyn Fn() -> bool + Sync)>,
) -> Option<Bitmap> {
    if wanted.is_some_and(|wanted| !wanted()) {
        return None;
    }
    let (page_width, page_height, rotate) = rotated_page(scene, rotation);
    let (scale, width, height) = page_render_size(page_width, page_height, scale);
    let options = SceneOptions {
        scale,
        white_background: true,
    };
    let mut bitmap = if rotation % 360 == 0 {
        // The usual path still writes straight into the buffer kitab receives.
        let mut bgra = vec![0u8; usize::from(width) * usize::from(height) * 4];
        render_into_cached_when(scene, &options, &mut bgra, image_cache, wanted)?;
        swap_red_blue(&mut bgra);
        Bitmap {
            width: u32::from(width),
            height: u32::from(height),
            bgra,
        }
    } else {
        into_bitmap(render_with_transform_cached_when(
            scene,
            &options,
            width,
            height,
            kitab_pdf_scene::kurbo::Affine::scale(scale) * rotate,
            Some(image_cache),
            wanted,
        )?)
    };
    // Match the GPU coverage curve for monochrome whole-page stand-ins.
    if let Some(ink) = scene.monochrome_ink() {
        text_contrast(&mut bitmap.bgra, ink);
    }
    Some(bitmap)
}
