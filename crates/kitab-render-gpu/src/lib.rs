//! GPU page renderer: a [`PageScene`] drawn by vello on the GPU, into a
//! Direct3D 12 texture the window samples where it lies.
//!
//! This is G2 of the GPU plan (`pdf/HANDOFF.md` §7): the path is
//!
//! ```text
//! PageScene            kitab-pdf-scene, from hayro's Device callbacks
//!   -> vello::Scene     src/scene.rs, item for item as the CPU renderer does
//!   -> wgpu (D3D12)     vello's compute rasterizer
//!   -> texture shared by NT handle   src/interop.rs (D17)
//!   -> RenderImage::kitab_from_shared_texture(handle, size)   (D18, gpui side)
//! ```
//!
//! Nothing here reads a page back to RAM to show it: [`GpuRenderer::read_pixels`]
//! exists for the parity test only, never for the display path.
//!
//! A page that uses something the GPU path cannot express yet (a soft mask,
//! G4) is reported as [`scene::Unsupported`], and the caller renders that page
//! with `kitab-render-cpu` instead — the page-level fallback of the plan.

mod chunk;
#[cfg(feature = "copy-metrics")]
pub mod copy_metrics;
pub mod image_blob_cache;
pub mod interop;
pub mod scene;

pub use chunk::ChunkRenderStats;

/// CPU page preparation, CPU encode/submission, and waiting for GPU completion
/// for the last ordinary page/tile render. Chunked renders use their separate
/// [`ChunkRenderStats`] and do not populate the single-scene split.
#[derive(Clone, Copy, Debug, Default)]
pub struct RenderTimings {
    pub prepare_ns: u64,
    pub encode_submit_ns: u64,
    pub wait_ns: u64,
}

use rayon::prelude::*;
use rayon::{ThreadPool, ThreadPoolBuilder};
use std::collections::HashMap;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};

// NT handles can be reused after a texture is released, even by a new renderer.
// A cached result must identify the allocation, not just the numeric handle.
static NEXT_TEXTURE_TOKEN: AtomicU64 = AtomicU64::new(1);

use anyhow::{Context as _, Result};
use kitab_pdf_scene::PageScene;
use vello::kurbo::{Affine, Rect};
use vello::peniko::Color;
use vello::wgpu;

pub use kitab_core::MaskTint;
pub use scene::Unsupported;

/// A fast, nonblocking check of whether this render is still useful.
/// It can run on a scene worker while the caller owns the GPU renderer lock.
/// Implementations must not re-enter the engine or acquire its locks.
pub type RenderCheck<'a> = dyn Fn() -> bool + Sync + 'a;

/// The view moved on. This is separate from an unsupported page or GPU failure:
/// callers must discard it instead of attempting a CPU fallback.
#[derive(Debug)]
pub struct RenderCancelled;

impl std::fmt::Display for RenderCancelled {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("render request is no longer wanted")
    }
}

impl std::error::Error for RenderCancelled {}

fn check_current(check: &RenderCheck<'_>) -> Result<()> {
    if check() {
        Ok(())
    } else {
        Err(RenderCancelled.into())
    }
}

/// A single pool for CPU preparation across renderers, never for GPU submission.
/// Configuration is read once; use a new process when comparing thread counts.
fn vector_pool() -> Option<&'static ThreadPool> {
    static POOL: OnceLock<Option<ThreadPool>> = OnceLock::new();
    POOL.get_or_init(|| {
        let available = std::thread::available_parallelism().map_or(1, usize::from);
        let workers = std::env::var("KITAB_PDF_VECTOR_THREADS")
            .ok()
            .and_then(|value| value.parse::<usize>().ok())
            .unwrap_or(8)
            .clamp(1, available.min(24));
        if workers == 1 {
            return None;
        }
        ThreadPoolBuilder::new()
            .num_threads(workers)
            .thread_name(|index| format!("kitab-pdf-vector-{index}"))
            .build()
            .ok()
    })
    .as_ref()
}

/// A rendered page, alive for as long as its [`GpuRenderer`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PageImage {
    /// The NT handle to hand to `RenderImage::kitab_from_shared_texture`.
    pub handle: u64,
    /// Texture width in device pixels.
    pub width: u32,
    /// Texture height in device pixels.
    pub height: u32,
    /// Set when the texture is one channel of coverage instead of colour: the
    /// window tints it with these two colours (D23).
    pub mask: Option<kitab_core::MaskTint>,
}

struct ChunkBatchItem {
    scratch: chunk::ChunkLease,
    x: u32,
    y: u32,
    width: u32,
    height: u32,
}

/// The full-screen pass that turns a colour page into coverage.
struct MaskPipeline {
    pipeline: wgpu::RenderPipeline,
    layout: wgpu::BindGroupLayout,
}

/// Turns the rendered page into eight bits of coverage: `coverage = (paper -
/// luma) / (paper - ink)`, which is the whole of what an ink-on-paper page holds.
///
/// `gamma` darkens the partially covered pixels (D31). Text drawn without hinting —
/// vello has no hinting — lands its stems on fractional pixel positions, so a two-pixel
/// stroke comes out as two 60 % grey pixels. As in Adobe's "stem darkening", the coverage
/// is passed through a power curve before it becomes the mask, which thickens thin strokes
/// back towards what a hinted rasteriser (MuPDF, SumatraPDF) shows at the same size.
const MASK_WGSL: &str = r#"
struct Params {
    ink: f32,
    paper: f32,
    gamma: f32,
    pad1: f32,
};

@group(0) @binding(0) var src: texture_2d<f32>;
@group(0) @binding(1) var<uniform> params: Params;

@vertex
fn vs_main(@builtin(vertex_index) index: u32) -> @builtin(position) vec4<f32> {
    let x = f32(i32(index) / 2) * 4.0 - 1.0;
    let y = f32(i32(index) % 2) * 4.0 - 1.0;
    return vec4<f32>(x, y, 0.0, 1.0);
}

@fragment
fn fs_main(@builtin(position) position: vec4<f32>) -> @location(0) vec4<f32> {
    let coord = vec2<i32>(i32(position.x), i32(position.y));
    let rgba = textureLoad(src, coord, 0);
    let luma = dot(rgba.rgb, vec3<f32>(0.2126, 0.7152, 0.0722));
    let span = max(params.paper - params.ink, 1.0e-4);
    let raw = clamp((params.paper - luma) / span, 0.0, 1.0);
    let gamma = max(params.gamma, 1.0e-3);
    let coverage = clamp(pow(raw, gamma) * params.pad1, 0.0, 1.0);
    return vec4<f32>(coverage, 0.0, 0.0, 1.0);
}
"#;

/// See [`MASK_WGSL`]: the power curve that darkens partial coverage of ink.
///
/// `1.0` changes nothing; smaller values thicken thin strokes, the way Adobe's stem
/// darkening does for unhinted text. `KITAB_PDF_TEXT_GAMMA` overrides the default.
pub fn text_contrast_gamma() -> f32 {
    std::env::var("KITAB_PDF_TEXT_GAMMA")
        .ok()
        .and_then(|value| value.trim().parse::<f32>().ok())
        .filter(|gamma| (0.2..=1.0).contains(gamma))
        .unwrap_or_else(|| kitab_core::text_contrast::text_contrast().0)
}

/// How much the coverage is *widened* on top of [`text_contrast_gamma`]'s darkening.
///
/// Gamma alone darkens a stem's edges without making the stem wider; a light typeface
/// (this book's `ShanHeiSun-Light`) stays visibly thinner than the hinted, substituted
/// face other readers show. `1.0` leaves the width alone, `KITAB_PDF_TEXT_GAIN` overrides.
pub fn text_contrast_gain() -> f32 {
    std::env::var("KITAB_PDF_TEXT_GAIN")
        .ok()
        .and_then(|value| value.trim().parse::<f32>().ok())
        .filter(|gain| (1.0..=2.0).contains(gain))
        .unwrap_or_else(|| kitab_core::text_contrast::text_contrast().1)
}

#[cfg(test)]
#[derive(Clone, Copy, PartialEq, Eq)]
enum RenderStage {
    ChunkSubmitted,
    PageComplete,
    MaskComplete,
}

/// Owns the Direct3D 12 device vello draws on and every page texture it handed out.
///
/// Field order is drop order: everything created *from* the device is declared
/// before it, because releasing a Direct3D 12 resource after its device — and in
/// particular a shared one — faults inside `D3D12Core.dll` on this driver. See
/// [`GpuRenderer::drop`].
pub struct GpuRenderer {
    /// Pages stay alive (and their shared handles valid) until the renderer goes.
    pages: HashMap<u64, interop::SharedTexture>,
    /// What each page texture cost, in bytes: a coverage page is a quarter of a
    /// colour page, so the budget has to remember which was which.
    page_bytes: HashMap<u64, u64>,
    /// Allocation identities, distinct even when Windows recycles an NT handle.
    page_tokens: HashMap<u64, u64>,
    /// The same handles in publication/use order, for [`GpuRenderer::evict_old_pages`].
    order: std::collections::VecDeque<u64>,
    /// When each page texture was made: a texture younger than
    /// [`GpuRenderer::EVICT_GRACE`] is never evicted, because the window has not
    /// opened it yet (its first paint comes a frame or two later).
    made_at: HashMap<u64, std::time::Instant>,
    texture_bytes: u64,
    readbacks: u64,
    mask: Option<MaskPipeline>,
    /// One colour texture reused by the mask pass: a page of ink on paper is
    /// drawn here first and turned into coverage. Creating a texture per page
    /// left the allocator with a heap per page it could not hand back, which is
    /// what made video memory climb while turning pages (M02632).
    mask_scratch: Option<(u32, u32, interop::SharedTexture)>,
    /// Per-request counters: scratch allocations must scale with unique chunk
    /// sizes rather than the number of chunks. Scratch itself is page-local.
    last_chunk_stats: ChunkRenderStats,
    last_render_timings: RenderTimings,
    #[cfg(test)]
    checkpoint: Option<Box<dyn Fn(RenderStage) + Send + Sync>>,
    renderer: vello::Renderer,
    info: wgpu::AdapterInfo,
    queue: wgpu::Queue,
    device: wgpu::Device,
}

fn is_buffer_overflow(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        matches!(
            cause.downcast_ref::<vello::Error>(),
            Some(vello::Error::BufferOverflow(_))
        )
    })
}

/// A leaf's rectangle in page units, padded so a shape just outside the leaf
/// still contributes its antialiasing to the edge pixels.
fn chunk_area(scale: f64, (x, y, w, h): (u32, u32, u32, u32)) -> Rect {
    let pad = 2.0 / scale.max(f64::MIN_POSITIVE);
    Rect::new(
        f64::from(x) / scale - pad,
        f64::from(y) / scale - pad,
        f64::from(x + w) / scale + pad,
        f64::from(y + h) / scale + pad,
    )
}

fn build_chunk(
    page: &PageScene,
    scale: f64,
    (x, y, w, h): (u32, u32, u32, u32),
    bounds: &[Option<Rect>],
    payloads: Option<&(dyn scene::ImagePayloads + Sync)>,
) -> Result<vello::Scene, Unsupported> {
    let root = Affine::translate((-f64::from(x), -f64::from(y))) * Affine::scale(scale);
    scene::to_vello_tile_culled_payloads(
        page,
        root,
        chunk_area(scale, (x, y, w, h)),
        bounds,
        payloads,
    )
}

/// Build independent rectangles on a reusable pool. Indexed collection preserves
/// the rectangle/result pairing, including TooComplex results used by the BFS.
fn build_chunks(
    page: &PageScene,
    scale: f64,
    rects: &[(u32, u32, u32, u32)],
    bounds: &[Option<Rect>],
    stats: &mut ChunkRenderStats,
    check: &RenderCheck<'_>,
    payloads: Option<&(dyn scene::ImagePayloads + Sync)>,
) -> Result<Vec<Result<vello::Scene, Unsupported>>> {
    check_current(check)?;
    if rects.is_empty() {
        return Ok(Vec::new());
    }
    let started = std::time::Instant::now();
    let nearest = kitab_pdf_scene::sampling::nearest();
    let build = |&rect| -> Result<_> {
        check_current(check)?;
        let scene = kitab_pdf_scene::sampling::with_nearest(nearest, || {
            build_chunk(page, scale, rect, bounds, payloads)
        });
        check_current(check)?;
        Ok(scene)
    };
    // Pixel count is a poor proxy for vector preparation: every rectangle scans
    // the source items, even when it covers an almost empty part of the page.
    let pool = (rects.len() > 1 && rects.len().saturating_mul(page.items.len()) >= 100_000)
        .then(vector_pool)
        .flatten();
    let results: Vec<_> = match pool {
        Some(pool) => pool.install(|| rects.par_iter().with_max_len(1).map(build).collect()),
        None => rects.iter().map(build).collect(),
    };
    stats.scene_us += started.elapsed().as_micros() as u64;
    check_current(check)?;
    results.into_iter().collect()
}

impl Drop for GpuRenderer {
    fn drop(&mut self) {
        // Belt and braces on top of the field order: the shared textures (and
        // their raw `ID3D12Resource` handles) go before the device does.
        self.pages.clear();
    }
}

/// Clockwise quarter-turn in page coordinates, before the device scale.
/// This is the same transform used by the CPU renderer; applying it at the
/// Vello scene root keeps page-space geometry, clip bounds and masks intact.
fn quarter_turn(width: f64, height: f64, rotation: u16) -> Result<Affine> {
    match rotation % 360 {
        0 => Ok(Affine::IDENTITY),
        90 => Ok(Affine::new([0.0, 1.0, -1.0, 0.0, height, 0.0])),
        180 => Ok(Affine::new([-1.0, 0.0, 0.0, -1.0, width, height])),
        270 => Ok(Affine::new([0.0, -1.0, 1.0, 0.0, 0.0, width])),
        other => anyhow::bail!("GPU rotation must be a quarter turn, got {other} degrees"),
    }
}

fn rotated_device_size(page: &PageScene, scale: f64, rotation: u16) -> Result<(u32, u32)> {
    let swap = matches!(rotation % 360, 90 | 270);
    let (width, height) = if swap {
        (page.height, page.width)
    } else {
        (page.width, page.height)
    };
    Ok((
        ((f64::from(width) * scale).round().max(1.0)) as u32,
        ((f64::from(height) * scale).round().max(1.0)) as u32,
    ))
}

/// Bounds of a device-pixel target in page space. The two-pixel margin keeps
/// antialiasing from shapes just outside the tile, exactly as the CPU fallback.
fn tile_page_area(root: Affine, size: (u32, u32)) -> Rect {
    let inverse = root.inverse();
    let right = f64::from(size.0);
    let bottom = f64::from(size.1);
    let mut bounds = [
        f64::INFINITY,
        f64::INFINITY,
        f64::NEG_INFINITY,
        f64::NEG_INFINITY,
    ];
    for (x, y) in [
        (-2.0, -2.0),
        (right + 2.0, -2.0),
        (right + 2.0, bottom + 2.0),
        (-2.0, bottom + 2.0),
    ] {
        let point = inverse * vello::kurbo::Point::new(x, y);
        bounds[0] = bounds[0].min(point.x);
        bounds[1] = bounds[1].min(point.y);
        bounds[2] = bounds[2].max(point.x);
        bounds[3] = bounds[3].max(point.y);
    }
    Rect::new(bounds[0], bounds[1], bounds[2], bounds[3])
}

impl GpuRenderer {
    /// Target for cached page textures. Large/high-DPI windows can need several
    /// colour pages plus sharp tiles at once; 128 MiB forced fresh handles out
    /// before the UI could import them during a zoom burst.
    pub const TEXTURE_BUDGET: u64 = 256 * 1024 * 1024;
    /// `KITAB_PDF_TEXTURE_BUDGET_MB=<n>` overrides the cache target. The window
    /// also holds references to imported textures, so this is not process VRAM.
    fn budget() -> u64 {
        std::env::var("KITAB_PDF_TEXTURE_BUDGET_MB")
            .ok()
            .and_then(|value| value.parse::<u64>().ok())
            .filter(|mb| *mb > 0)
            .map_or(Self::TEXTURE_BUDGET, |mb| mb.saturating_mul(1024 * 1024))
    }
    /// Give the window time to open a shared handle before it is closed.
    pub const EVICT_GRACE: std::time::Duration = std::time::Duration::from_secs(2);
    /// Maximum burst allowance. Unlike the cache target, this can force an old
    /// fresh texture out; keep the most recently published one in every case.
    pub const TEXTURE_CAP: u64 = 512 * 1024 * 1024;
    /// Whether wgpu may keep spare allocations around for speed.
    ///
    /// `MemoryUsage` is the default: the Direct3D 12 backend otherwise keeps
    /// staging buffers and descriptor heaps alive between frames, and an idle
    /// renderer then costs 178 MB instead of 58 MB with no page texture in it
    /// (D28 probe `renderer_footprint`). Page rendering measured the same either
    /// way (`page_probe war.pdf 40`: 29.5 ms vs 28.7 ms first page, 6.7 vs 6.7
    /// at 2×). `KITAB_PDF_MEMORY_HINTS=performance` brings the old default back
    /// for comparing.
    fn memory_hints() -> wgpu::MemoryHints {
        match std::env::var("KITAB_PDF_MEMORY_HINTS").as_deref() {
            // The pre-D28 default, kept for comparing render speed.
            Ok("performance") => wgpu::MemoryHints::Performance,
            _ => wgpu::MemoryHints::MemoryUsage,
        }
    }
    /// Open the Direct3D 12 device and build vello's pipelines.
    ///
    /// Shader compilation is the slow part (a second or two); do it once.
    pub fn new() -> Result<Self> {
        Self::for_adapter(None)
    }

    /// Only the window's adapter can import our ordinary D3D12 shared handles.
    /// Headless renderers have no such constraint.
    pub fn for_adapter(luid: Option<u64>) -> Result<Self> {
        let mut descriptor = wgpu::InstanceDescriptor::new_without_display_handle();
        descriptor.backends = wgpu::Backends::DX12;
        let instance = wgpu::Instance::new(descriptor);
        let adapter = if let Some(luid) = luid {
            #[cfg(windows)]
            {
                pollster::block_on(instance.enumerate_adapters(wgpu::Backends::DX12))
                    .into_iter()
                    .find(|adapter| {
                        // SAFETY: only read the descriptor while holding the HAL guard.
                        let Some(hal) = (unsafe { adapter.as_hal::<wgpu::hal::api::Dx12>() })
                        else {
                            return false;
                        };
                        unsafe { hal.raw_adapter().GetDesc1() }.is_ok_and(|desc| {
                            let id = desc.AdapterLuid;
                            luid != 0
                                && (u64::from(id.LowPart) | ((id.HighPart as u64) << 32)) == luid
                        })
                    })
                    .with_context(|| format!("no DX12 adapter matching window LUID {luid:#x}"))?
            }
            #[cfg(not(windows))]
            anyhow::bail!("DXGI adapter {luid:#x} requires Windows")
        } else {
            pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
                power_preference: wgpu::PowerPreference::HighPerformance,
                compatible_surface: None,
                force_fallback_adapter: false,
                apply_limit_buckets: false,
            }))
            .context("no Direct3D 12 adapter for the GPU renderer")?
        };
        let info = adapter.get_info();
        let (device, queue) = pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
            label: Some("kitab-render-gpu"),
            required_features: wgpu::Features::empty(),
            required_limits: adapter.limits(),
            experimental_features: wgpu::ExperimentalFeatures::disabled(),
            memory_hints: Self::memory_hints(),
            trace: wgpu::Trace::Off,
        }))
        .context("creating the Direct3D 12 device")?;
        let renderer = vello::Renderer::new(
            &device,
            vello::RendererOptions {
                antialiasing_support: vello::AaSupport::all(),
                ..Default::default()
            },
        )
        .context("building vello's pipelines")?;
        Ok(Self {
            pages: HashMap::new(),
            page_bytes: HashMap::new(),
            page_tokens: HashMap::new(),
            order: std::collections::VecDeque::new(),
            made_at: HashMap::new(),
            texture_bytes: 0,
            readbacks: 0,
            mask: None,
            mask_scratch: None,
            last_chunk_stats: ChunkRenderStats::default(),
            last_render_timings: RenderTimings::default(),
            #[cfg(test)]
            checkpoint: None,
            renderer,
            info,
            queue,
            device,
        })
    }

    /// Which adapter the renderer runs on ("NVIDIA GeForce ... (Dx12)").
    pub fn adapter(&self) -> &wgpu::AdapterInfo {
        &self.info
    }

    /// Whether this adapter shares memory and raster capacity with the CPU
    /// rather than being a dedicated GPU. Dense pure-vector pages can be
    /// cheaper on the native CPU rasterizer here (D116: an Intel integrated
    /// adapter spent 146–228 ms waiting for chunked Vello work, while direct
    /// CPU rasterization took 69–120 ms).
    pub fn is_integrated_or_software(&self) -> bool {
        matches!(
            self.info.device_type,
            wgpu::DeviceType::IntegratedGpu | wgpu::DeviceType::Cpu
        )
    }

    /// The Direct3D 12 device vello draws on, for callers that upload their own
    /// textures to it.
    pub fn device(&self) -> &wgpu::Device {
        &self.device
    }

    /// The queue those uploads would be recorded on.
    pub fn queue(&self) -> &wgpu::Queue {
        &self.queue
    }

    /// Render `page` at `scale` device pixels per page pixel into a texture
    /// the window can sample, and return it.
    ///
    /// Waits for the GPU to finish: the window's Direct3D 11 device has no way
    /// to wait on this device, and it may sample the texture the moment the
    /// paint that called this returns.
    pub fn render_page(&mut self, page: &PageScene, scale: f64) -> Result<PageImage> {
        self.render_page_with(page, scale, None)
    }

    /// [`Self::render_page`], with per-item bounds so a page too big for one
    /// vello scene is drawn in chunks instead of falling back to the CPU.
    pub fn render_page_with(
        &mut self,
        page: &PageScene,
        scale: f64,
        bounds: Option<&[Option<Rect>]>,
    ) -> Result<PageImage> {
        self.render_page_with_check(page, scale, bounds, &|| true)
    }

    /// Render while the request remains current. The callback can run on a
    /// preparation worker and must only read nonblocking request state.
    pub fn render_page_with_check(
        &mut self,
        page: &PageScene,
        scale: f64,
        bounds: Option<&[Option<Rect>]>,
        check: &RenderCheck<'_>,
    ) -> Result<PageImage> {
        self.render_page_with_check_payloads(page, scale, bounds, check, None)
    }

    /// [`Self::render_page_with_check`], reusing image bytes the caller has
    /// already copied once (see [`image_blob_cache`]).
    pub fn render_page_with_check_payloads(
        &mut self,
        page: &PageScene,
        scale: f64,
        bounds: Option<&[Option<Rect>]>,
        check: &RenderCheck<'_>,
        payloads: Option<&(dyn scene::ImagePayloads + Sync)>,
    ) -> Result<PageImage> {
        self.render_page_with_rotation_check_payloads(page, scale, 0, bounds, check, payloads)
    }

    /// Render a page with a clockwise quarter-turn at the scene root. The
    /// returned shared texture has rotated device dimensions; page-space image
    /// bytes and the caller's tile coordinates do not change.
    pub fn render_page_with_rotation_check_payloads(
        &mut self,
        page: &PageScene,
        scale: f64,
        rotation: u16,
        bounds: Option<&[Option<Rect>]>,
        check: &RenderCheck<'_>,
        payloads: Option<&(dyn scene::ImagePayloads + Sync)>,
    ) -> Result<PageImage> {
        check_current(check)?;
        self.last_chunk_stats = ChunkRenderStats::default();
        self.last_render_timings = RenderTimings::default();
        let rotate = quarter_turn(f64::from(page.width), f64::from(page.height), rotation)?;
        let (width, height) = rotated_device_size(page, scale, rotation)?;
        let prepare_started = std::time::Instant::now();
        let prepared = scene::to_vello_with_payloads(page, Affine::scale(scale) * rotate, payloads);
        self.last_render_timings.prepare_ns = prepare_started.elapsed().as_nanos() as u64;
        check_current(check)?;
        match prepared {
            Err(Unsupported::TooComplex) if bounds.is_some() => {
                if rotation % 360 != 0 {
                    // The chunk assembler currently maps unrotated page
                    // rectangles. Refuse it rather than producing an unrotated
                    // stand-in with swapped dimensions; the engine falls back.
                    return Err(Unsupported::TooComplex.into());
                }
                let result = self.render_page_chunked(
                    page,
                    scale,
                    width,
                    height,
                    bounds.expect("checked"),
                    false,
                    check,
                    payloads,
                );
                self.last_render_timings = RenderTimings::default();
                result
            }
            Err(error) => Err(error.into()),
            Ok(vello_scene) => self.render_whole_scene_into_checked(
                &vello_scene,
                page,
                scale,
                rotation,
                width,
                height,
                bounds,
                check,
                payloads,
            ),
        }
    }

    /// Draw a page no single vello scene can hold. Every leaf is copied into
    /// the final page immediately, before its scratch texture can be reused.
    /// The rectangles partition the whole target, including white regions.
    fn render_page_chunked(
        &mut self,
        page: &PageScene,
        scale: f64,
        width: u32,
        height: u32,
        bounds: &[Option<Rect>],
        guard_overflow: bool,
        check: &RenderCheck<'_>,
        payloads: Option<&(dyn scene::ImagePayloads + Sync)>,
    ) -> Result<PageImage> {
        check_current(check)?;
        let target = interop::create_shared_texture(&self.device, width, height)?;
        let mut scratch = chunk::ChunkTextures::default();
        let mut batch: Vec<ChunkBatchItem> = Vec::with_capacity(Self::CHUNK_BATCH);
        let timing = std::env::var_os("KITAB_CHUNK_TIMING").is_some();
        let started = std::time::Instant::now();
        // Independent rectangles are prepared dynamically; submission and the
        // image atlas stay on this thread. Completed layers overlap GPU work.
        let prepared = (|| {
            let leaves = self.collect_chunks(
                page,
                scale,
                width,
                height,
                bounds,
                &target.texture,
                &mut scratch,
                &mut batch,
                check,
                payloads,
                guard_overflow,
            )?;
            check_current(check)?;
            self.flush_chunk_batch(&target.texture, &mut scratch, &mut batch)?;
            Ok::<_, anyhow::Error>(leaves)
        })();
        let rendered = started.elapsed();
        // Vello can submit before returning an atlas error. Drain on errors and
        // cancellation too, while the target and outstanding scratch are alive.
        let waited_for_gpu = self
            .device
            .poll(wgpu::PollType::Wait {
                submission_index: None,
                timeout: None,
            })
            .context("waiting for the chunked page");
        self.last_chunk_stats = scratch.stats;
        let leaves = prepared?;
        waited_for_gpu?;
        #[cfg(test)]
        if let Some(checkpoint) = &self.checkpoint {
            checkpoint(RenderStage::PageComplete);
        }
        check_current(check)?;
        let waited = started.elapsed();
        if timing {
            let stats = scratch.stats;
            eprintln!(
                "chunked {width}x{height}: build+draw {:.1} ms ({leaves} leaves, scene {:.1}, vello {:.1}, copies {:.1}), wait {:.1}; allocations {} / reuses {}",
                rendered.as_secs_f64() * 1000.0,
                stats.scene_us as f64 / 1000.0,
                stats.render_us as f64 / 1000.0,
                (rendered.as_secs_f64() * 1000.0)
                    - (stats.scene_us as f64 / 1000.0)
                    - (stats.render_us as f64 / 1000.0),
                (waited - rendered).as_secs_f64() * 1000.0,
                stats.allocations,
                stats.reuses
            );
        }
        self.last_chunk_stats = scratch.stats;
        let handle = target.handle;
        self.register_page(handle, target, width, height, 4);
        Ok(PageImage {
            handle,
            width,
            height,
            mask: None,
        })
    }

    /// Allocation/reuse counters for the last [`Self::render_page_with`] call.
    /// A page drawn without chunks reports zeroes.
    pub fn chunk_stats(&self) -> ChunkRenderStats {
        self.last_chunk_stats
    }

    /// CPU preparation, Vello encode/submission, and completion wait for the
    /// last ordinary single-scene page or tile render. The three fields sum to
    /// the renderer-internal work, excluding target validation and publication.
    pub fn last_render_timings(&self) -> RenderTimings {
        self.last_render_timings
    }

    /// Render one tile of `page`: the same pixels the full page would have in
    /// that rectangle, but only that many of them.
    ///
    /// `origin` is the tile's top-left in device pixels of the full page, the
    /// way [`kitab_pdf_scene`]'s callers ask for tiles.
    pub fn render_tile(
        &mut self,
        page: &PageScene,
        scale: f64,
        origin: (u32, u32),
        size: (u32, u32),
        bounds: Option<&[Option<Rect>]>,
    ) -> Result<PageImage> {
        self.render_tile_with_check(page, scale, origin, size, bounds, &|| true)
    }

    /// [`Self::render_tile`] with cooperative cancellation before preparation,
    /// GPU submission and publication.
    pub fn render_tile_with_check(
        &mut self,
        page: &PageScene,
        scale: f64,
        origin: (u32, u32),
        size: (u32, u32),
        bounds: Option<&[Option<Rect>]>,
        check: &RenderCheck<'_>,
    ) -> Result<PageImage> {
        self.render_tile_with_check_payloads(page, scale, origin, size, bounds, check, None)
    }

    /// [`Self::render_tile_with_check`], reusing image bytes across tiles.
    pub fn render_tile_with_check_payloads(
        &mut self,
        page: &PageScene,
        scale: f64,
        origin: (u32, u32),
        size: (u32, u32),
        bounds: Option<&[Option<Rect>]>,
        check: &RenderCheck<'_>,
        payloads: Option<&(dyn scene::ImagePayloads + Sync)>,
    ) -> Result<PageImage> {
        self.render_tile_with_rotation_check_payloads(
            page, scale, 0, origin, size, bounds, check, payloads,
        )
    }

    /// Render one device-pixel tile of a clockwise quarter-turned page.
    /// `origin` stays in the rotated page's device coordinates. Culling works
    /// through the inverse root transform, so rotated tiles select the same
    /// page geometry as an unrotated page view of that rectangle.
    pub fn render_tile_with_rotation_check_payloads(
        &mut self,
        page: &PageScene,
        scale: f64,
        rotation: u16,
        origin: (u32, u32),
        size: (u32, u32),
        bounds: Option<&[Option<Rect>]>,
        check: &RenderCheck<'_>,
        payloads: Option<&(dyn scene::ImagePayloads + Sync)>,
    ) -> Result<PageImage> {
        check_current(check)?;
        self.last_render_timings = RenderTimings::default();
        let rotate = quarter_turn(f64::from(page.width), f64::from(page.height), rotation)?;
        let root = Affine::translate((-(f64::from(origin.0)), -(f64::from(origin.1))))
            * Affine::scale(scale)
            * rotate;
        // Only drawings intersecting this page-space area are encoded. Applying
        // the inverse root handles all four quarter turns and fractional scale
        // without maintaining a second, rotation-specific set of culling rules.
        let area = tile_page_area(root, size);
        let prepare_started = std::time::Instant::now();
        let vello_scene = match bounds {
            Some(bounds) => {
                scene::to_vello_tile_culled_payloads(page, root, area, bounds, payloads)?
            }
            None => scene::to_vello_tile(page, root, area)?,
        };
        self.last_render_timings.prepare_ns = prepare_started.elapsed().as_nanos() as u64;
        check_current(check)?;
        self.render_scene_into_checked(&vello_scene, size.0.max(1), size.1.max(1), check)
    }

    /// Tile render using an immutable [`scene::SceneIndex`] built once for a
    /// compiled page. Keeping this as an additional entry point leaves the
    /// bounds-slice compatibility path and its callers unchanged.
    pub fn render_tile_indexed_with_check_payloads(
        &mut self,
        page: &PageScene,
        scale: f64,
        origin: (u32, u32),
        size: (u32, u32),
        index: &scene::SceneIndex,
        check: &RenderCheck<'_>,
        payloads: Option<&(dyn scene::ImagePayloads + Sync)>,
    ) -> Result<PageImage> {
        check_current(check)?;
        let root = Affine::translate((-(f64::from(origin.0)), -(f64::from(origin.1))))
            * Affine::scale(scale);
        let pad = 2.0 / scale.max(f64::MIN_POSITIVE);
        let area = Rect::new(
            f64::from(origin.0) / scale - pad,
            f64::from(origin.1) / scale - pad,
            f64::from(origin.0 + size.0) / scale + pad,
            f64::from(origin.1 + size.1) / scale + pad,
        );
        let vello_scene = scene::to_vello_tile_indexed_payloads(page, root, area, index, payloads)?;
        check_current(check)?;
        self.render_scene_into_checked(&vello_scene, size.0.max(1), size.1.max(1), check)
    }

    /// Render `page` as a page of ink on paper: one channel of coverage plus the
    /// two colours, a quarter of the memory of the RGBA page (D23).
    ///
    /// The page is drawn as usual into a throw-away RGBA texture, then a
    /// full-screen pass turns it into coverage. `tint` says what the mask stands
    /// for; it is chosen by whoever classified the page (the engine).
    pub fn render_page_masked(
        &mut self,
        page: &PageScene,
        scale: f64,
        tint: kitab_core::MaskTint,
    ) -> Result<PageImage> {
        self.render_page_masked_with_contrast(
            page,
            scale,
            tint,
            text_contrast_gamma(),
            text_contrast_gain(),
        )
    }

    /// Render with the same contrast snapshot used by the caller's cache key.
    /// Reading the global setting again during encoding could otherwise store
    /// new pixels under the previous setting when the UI changes it mid-render.
    pub fn render_page_masked_with_contrast(
        &mut self,
        page: &PageScene,
        scale: f64,
        tint: kitab_core::MaskTint,
        gamma: f32,
        gain: f32,
    ) -> Result<PageImage> {
        self.render_page_masked_with_contrast_check(page, scale, tint, gamma, gain, &|| true)
    }

    /// [`Self::render_page_masked_with_contrast`] with the same cancellation
    /// contract as the RGBA and tile paths.
    #[allow(clippy::too_many_arguments)]
    pub fn render_page_masked_with_contrast_check(
        &mut self,
        page: &PageScene,
        scale: f64,
        tint: kitab_core::MaskTint,
        gamma: f32,
        gain: f32,
        check: &RenderCheck<'_>,
    ) -> Result<PageImage> {
        self.render_page_masked_with_contrast_check_payloads(
            page, scale, tint, gamma, gain, check, None,
        )
    }

    /// [`Self::render_page_masked_with_contrast_check`], reusing image bytes.
    #[allow(clippy::too_many_arguments)]
    pub fn render_page_masked_with_contrast_check_payloads(
        &mut self,
        page: &PageScene,
        scale: f64,
        tint: kitab_core::MaskTint,
        gamma: f32,
        gain: f32,
        check: &RenderCheck<'_>,
        payloads: Option<&(dyn scene::ImagePayloads + Sync)>,
    ) -> Result<PageImage> {
        check_current(check)?;
        // Mask creation has an extra conversion pass and a second completion
        // wait. Its partial clocks must not survive into the next query.
        self.last_render_timings = RenderTimings::default();
        let width = ((f64::from(page.width) * scale).round().max(1.0)) as u32;
        let height = ((f64::from(page.height) * scale).round().max(1.0)) as u32;
        let vello_scene = scene::to_vello_with_payloads(page, Affine::scale(scale), payloads)?;
        check_current(check)?;
        let scratch = match self.mask_scratch.take() {
            Some((w, h, texture)) if w == width && h == height => texture,
            _ => interop::create_shared_texture(&self.device, width, height)?,
        };
        let rendered = (|| {
            if let Err(error) = self.draw_into_checked(&vello_scene, width, height, &scratch) {
                if !is_buffer_overflow(&error) {
                    return Err(error);
                }
                self.draw_page_chunks_into(
                    page, scale, width, height, &scratch, check, payloads,
                )?;
            }
            check_current(check)?;
            let mask = interop::create_shared_texture_with(
                &self.device,
                width,
                height,
                interop::SharedFormat::R8,
            )?;
            let converted = self.mask_pass(&scratch, &mask, tint, gamma, gain);
            let waited = self
                .device
                .poll(wgpu::PollType::Wait {
                    submission_index: None,
                    timeout: None,
                })
                .context("waiting for the coverage page");
            converted?;
            waited?;
            #[cfg(test)]
            if let Some(checkpoint) = &self.checkpoint {
                checkpoint(RenderStage::MaskComplete);
            }
            check_current(check)?;
            Ok::<_, anyhow::Error>(mask)
        })();
        if rendered.is_err() {
            // Scratch may have been used by a submitted recording even on error.
            let _ = self.device.poll(wgpu::PollType::Wait {
                submission_index: None,
                timeout: None,
            });
        }
        self.mask_scratch = Some((width, height, scratch));
        let mask = rendered?;
        self.last_render_timings = RenderTimings::default();
        let handle = mask.handle;
        self.register_page(handle, mask, width, height, 1);
        Ok(PageImage {
            handle,
            width,
            height,
            mask: Some(tint),
        })
    }

    /// Turn the rendered page (`source`, RGBA) into coverage in `mask` (R8).
    fn mask_pass(
        &mut self,
        source: &interop::SharedTexture,
        mask: &interop::SharedTexture,
        tint: kitab_core::MaskTint,
        gamma: f32,
        gain: f32,
    ) -> Result<()> {
        self.ensure_mask_pipeline()?;
        let (pipeline, layout) = {
            let mask = self.mask.as_ref().expect("just built");
            (mask.pipeline.clone(), mask.layout.clone())
        };
        let source_view = source
            .texture
            .create_view(&wgpu::TextureViewDescriptor::default());
        let target_view = mask
            .texture
            .create_view(&wgpu::TextureViewDescriptor::default());
        // ink and paper are grey for a monochrome page; the shader works on
        // luminance, so one channel each is enough.
        let ink = tint.ink[0];
        let paper = tint.paper[0];
        let mut bytes = [0u8; 16];
        bytes[0..4].copy_from_slice(&ink.to_le_bytes());
        bytes[4..8].copy_from_slice(&paper.to_le_bytes());
        bytes[8..12].copy_from_slice(&gamma.to_le_bytes());
        bytes[12..16].copy_from_slice(&gain.to_le_bytes());
        let uniform = self.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("kitab mask tint"),
            size: 16,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        self.queue.write_buffer(&uniform, 0, &bytes);
        let bind_group = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("kitab mask"),
            layout: &layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(&source_view),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: uniform.as_entire_binding(),
                },
            ],
        });
        let mut encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("kitab mask"),
            });
        {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("kitab mask"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &target_view,
                    resolve_target: None,
                    depth_slice: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
            pass.set_pipeline(&pipeline);
            pass.set_bind_group(0, &bind_group, &[]);
            pass.draw(0..3, 0..1);
        }
        self.queue.submit([encoder.finish()]);
        Ok(())
    }

    /// The pipeline that turns a colour page into coverage, built once.
    fn ensure_mask_pipeline(&mut self) -> Result<()> {
        if self.mask.is_none() {
            let module = self
                .device
                .create_shader_module(wgpu::ShaderModuleDescriptor {
                    label: Some("kitab mask"),
                    source: wgpu::ShaderSource::Wgsl(MASK_WGSL.into()),
                });
            let layout = self
                .device
                .create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                    label: Some("kitab mask"),
                    entries: &[
                        wgpu::BindGroupLayoutEntry {
                            binding: 0,
                            visibility: wgpu::ShaderStages::FRAGMENT,
                            ty: wgpu::BindingType::Texture {
                                sample_type: wgpu::TextureSampleType::Float { filterable: false },
                                view_dimension: wgpu::TextureViewDimension::D2,
                                multisampled: false,
                            },
                            count: None,
                        },
                        wgpu::BindGroupLayoutEntry {
                            binding: 1,
                            visibility: wgpu::ShaderStages::FRAGMENT,
                            ty: wgpu::BindingType::Buffer {
                                ty: wgpu::BufferBindingType::Uniform,
                                has_dynamic_offset: false,
                                min_binding_size: None,
                            },
                            count: None,
                        },
                    ],
                });
            let pipeline_layout =
                self.device
                    .create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                        label: Some("kitab mask"),
                        bind_group_layouts: &[Some(&layout)],
                        immediate_size: 0,
                    });
            let pipeline = self
                .device
                .create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                    label: Some("kitab mask"),
                    layout: Some(&pipeline_layout),
                    vertex: wgpu::VertexState {
                        module: &module,
                        entry_point: Some("vs_main"),
                        buffers: &[],
                        compilation_options: Default::default(),
                    },
                    fragment: Some(wgpu::FragmentState {
                        module: &module,
                        entry_point: Some("fs_main"),
                        targets: &[Some(wgpu::ColorTargetState {
                            format: wgpu::TextureFormat::R8Unorm,
                            blend: None,
                            write_mask: wgpu::ColorWrites::RED,
                        })],
                        compilation_options: Default::default(),
                    }),
                    primitive: wgpu::PrimitiveState::default(),
                    depth_stencil: None,
                    multisample: wgpu::MultisampleState::default(),
                    multiview_mask: None,
                    cache: None,
                });
            self.mask = Some(MaskPipeline { pipeline, layout });
        }
        Ok(())
    }

    /// Draw a whole-page scene, splitting it into chunks when Vello reports
    /// that its bump-allocated instruction buffer overflowed. Whole-page
    /// scenes are the only ones large enough to hit the fixed ptcl buffer;
    /// tiles and ordinary chunks keep the cheaper unchecked path.
    #[allow(clippy::too_many_arguments)]
    fn render_whole_scene_into_checked(
        &mut self,
        vello_scene: &vello::Scene,
        page: &PageScene,
        scale: f64,
        rotation: u16,
        width: u32,
        height: u32,
        bounds: Option<&[Option<Rect>]>,
        check: &RenderCheck<'_>,
        payloads: Option<&(dyn scene::ImagePayloads + Sync)>,
    ) -> Result<PageImage> {
        check_current(check)?;
        let shared = match self.draw_scene_checked(vello_scene, width, height) {
            Ok(shared) => shared,
            Err(error) if is_buffer_overflow(&error) && rotation % 360 == 0 => {
                let owned;
                let rects = match bounds {
                    Some(bounds) => bounds,
                    None => {
                        owned = page.item_bounds();
                        &owned
                    }
                };
                return self.render_page_chunked(
                    page, scale, width, height, rects, true, check, payloads,
                );
            }
            Err(error) => return Err(error),
        };
        #[cfg(test)]
        if let Some(checkpoint) = &self.checkpoint {
            checkpoint(RenderStage::PageComplete);
        }
        check_current(check)?;
        let handle = shared.handle;
        self.register_page(handle, shared, width, height, 4);
        Ok(PageImage {
            handle,
            width,
            height,
            mask: None,
        })
    }

    /// Draw all chunks of a page into an existing RGBA target. Used when a
    /// masked whole-page scene overflowed, before the coverage pass reads it.
    #[allow(clippy::too_many_arguments)]
    fn draw_page_chunks_into(
        &mut self,
        page: &PageScene,
        scale: f64,
        width: u32,
        height: u32,
        target: &interop::SharedTexture,
        check: &RenderCheck<'_>,
        payloads: Option<&(dyn scene::ImagePayloads + Sync)>,
    ) -> Result<()> {
        let bounds = page.item_bounds();
        let mut scratch = chunk::ChunkTextures::default();
        let mut batch = Vec::with_capacity(Self::CHUNK_BATCH);
        let prepared = (|| {
            let leaves = self.collect_chunks(
                page,
                scale,
                width,
                height,
                &bounds,
                &target.texture,
                &mut scratch,
                &mut batch,
                check,
                payloads,
                true,
            )?;
            check_current(check)?;
            self.flush_chunk_batch(&target.texture, &mut scratch, &mut batch)?;
            Ok::<_, anyhow::Error>(leaves)
        })();
        let waited = self
            .device
            .poll(wgpu::PollType::Wait {
                submission_index: None,
                timeout: None,
            })
            .context("waiting for the chunked mask page");
        self.last_chunk_stats = scratch.stats;
        prepared?;
        waited?;
        check_current(check)?;
        Ok(())
    }

    /// Draw an already-built scene, publishing only a complete, current texture.
    fn render_scene_into_checked(
        &mut self,
        vello_scene: &vello::Scene,
        width: u32,
        height: u32,
        check: &RenderCheck<'_>,
    ) -> Result<PageImage> {
        check_current(check)?;
        let shared = self.draw_scene(vello_scene, width, height)?;
        #[cfg(test)]
        if let Some(checkpoint) = &self.checkpoint {
            checkpoint(RenderStage::PageComplete);
        }
        check_current(check)?;
        let handle = shared.handle;
        self.register_page(handle, shared, width, height, 4);
        Ok(PageImage {
            handle,
            width,
            height,
            mask: None,
        })
    }

    /// Draw a vello scene into a fresh shared RGBA texture (not yet kept).
    fn draw_scene(
        &mut self,
        vello_scene: &vello::Scene,
        width: u32,
        height: u32,
    ) -> Result<interop::SharedTexture> {
        let shared = interop::create_shared_texture(&self.device, width, height)?;
        self.draw_into(vello_scene, width, height, &shared)?;
        Ok(shared)
    }

    /// [`Self::draw_scene`] with overflow detection for a whole-page scene.
    fn draw_scene_checked(
        &mut self,
        vello_scene: &vello::Scene,
        width: u32,
        height: u32,
    ) -> Result<interop::SharedTexture> {
        let shared = interop::create_shared_texture(&self.device, width, height)?;
        self.draw_into_checked(vello_scene, width, height, &shared)?;
        Ok(shared)
    }

    /// Draw a vello scene into `shared`, a `width`×`height` texture.
    fn draw_into(
        &mut self,
        vello_scene: &vello::Scene,
        width: u32,
        height: u32,
        shared: &interop::SharedTexture,
    ) -> Result<()> {
        let view = shared
            .texture
            .create_view(&wgpu::TextureViewDescriptor::default());
        let encode_started = std::time::Instant::now();
        let rendered = self
            .renderer
            .render_to_texture(
                &self.device,
                &self.queue,
                vello_scene,
                &view,
                &vello::RenderParams {
                    base_color: Color::WHITE,
                    width,
                    height,
                    antialiasing_method: vello::AaConfig::Area,
                },
            )
            .context("vello render");
        self.last_render_timings.encode_submit_ns += encode_started.elapsed().as_nanos() as u64;
        let wait_started = std::time::Instant::now();
        let waited = self
            .device
            .poll(wgpu::PollType::Wait {
                submission_index: None,
                timeout: None,
            })
            .context("waiting for the rendered page");
        self.last_render_timings.wait_ns += wait_started.elapsed().as_nanos() as u64;
        rendered?;
        waited?;
        Ok(())
    }

    /// [`Self::draw_into`] wrapping Vello's checked render: a silent ptcl (or
    /// other bump buffer) overflow becomes an error the caller can retry in
    /// chunks or hand to the CPU renderer, never an all-black page.
    fn draw_into_checked(
        &mut self,
        vello_scene: &vello::Scene,
        width: u32,
        height: u32,
        shared: &interop::SharedTexture,
    ) -> Result<()> {
        let view = shared
            .texture
            .create_view(&wgpu::TextureViewDescriptor::default());
        let started = std::time::Instant::now();
        let rendered = self
            .renderer
            .render_to_texture_checked(
                &self.device,
                &self.queue,
                vello_scene,
                &view,
                &vello::RenderParams {
                    base_color: Color::WHITE,
                    width,
                    height,
                    antialiasing_method: vello::AaConfig::Area,
                },
            )
            .context("vello checked render");
        self.last_render_timings.encode_submit_ns += started.elapsed().as_nanos() as u64;
        let wait_started = std::time::Instant::now();
        let waited = self
            .device
            .poll(wgpu::PollType::Wait {
                submission_index: None,
                timeout: None,
            })
            .context("waiting for the rendered checked page");
        self.last_render_timings.wait_ns += wait_started.elapsed().as_nanos() as u64;
        rendered?;
        waited?;
        Ok(())
    }

    /// Leaf rectangles keep their scratch alive until the batch's copies have
    /// been submitted; a fourth draw would need a new allocation anyway.
    const CHUNK_BATCH: usize = 3;

    /// Split the page until every rectangle encodes, drawing each piece as soon
    /// as its level is complete. Submitting a piece returns without waiting, so
    /// the GPU works through one level while the CPU builds the next.
    #[allow(clippy::too_many_arguments)]
    fn collect_chunks(
        &mut self,
        page: &PageScene,
        scale: f64,
        width: u32,
        height: u32,
        bounds: &[Option<Rect>],
        target: &wgpu::Texture,
        scratch: &mut chunk::ChunkTextures,
        batch: &mut Vec<ChunkBatchItem>,
        check: &RenderCheck<'_>,
        payloads: Option<&(dyn scene::ImagePayloads + Sync)>,
        guard_overflow: bool,
    ) -> Result<usize> {
        let mut leaves = 0usize;
        let mut frontier = vec![(0u32, 0u32, width, height)];
        let mut depth = 0u32;
        while !frontier.is_empty() && depth < 6 {
            check_current(check)?;
            let mut splits = Vec::new();
            let mut terminal = Vec::new();
            for rect in frontier.drain(..) {
                if rect.2 > 32 && rect.3 > 32 {
                    let (x, y, w, h) = rect;
                    let (hw, hh) = (w / 2, h / 2);
                    splits.extend([
                        (x, y, hw, hh),
                        (x + hw, y, w - hw, hh),
                        (x, y + hh, hw, h - hh),
                        (x + hw, y + hh, w - hw, h - hh),
                    ]);
                } else {
                    terminal.push(rect);
                }
            }
            for (rect, product) in splits.iter().copied().zip(build_chunks(
                page,
                scale,
                &splits,
                bounds,
                &mut scratch.stats,
                check,
                payloads,
            )?) {
                match product {
                    Ok(scene) => {
                        match self.render_chunk(
                            &scene,
                            rect,
                            target,
                            scratch,
                            batch,
                            check,
                            guard_overflow,
                        ) {
                            Ok(()) => leaves += 1,
                            Err(error)
                                if guard_overflow
                                    && is_buffer_overflow(&error)
                                    && rect.2 > 32
                                    && rect.3 > 32 =>
                            {
                                check_current(check)?;
                                frontier.push(rect);
                            }
                            Err(error) => return Err(error),
                        }
                    }
                    Err(Unsupported::TooComplex) => frontier.push(rect),
                    Err(error) => return Err(error.into()),
                }
            }
            for (rect, product) in terminal.iter().copied().zip(build_chunks(
                page,
                scale,
                &terminal,
                bounds,
                &mut scratch.stats,
                check,
                payloads,
            )?) {
                match product {
                    Ok(scene) => {
                        match self.render_chunk(
                            &scene,
                            rect,
                            target,
                            scratch,
                            batch,
                            check,
                            guard_overflow,
                        ) {
                            Ok(()) => leaves += 1,
                            Err(error)
                                if guard_overflow
                                    && is_buffer_overflow(&error)
                                    && rect.2 > 32
                                    && rect.3 > 32 =>
                            {
                                check_current(check)?;
                                frontier.push(rect);
                            }
                            Err(error) => return Err(error),
                        }
                    }
                    Err(error) => return Err(error.into()),
                }
            }
            depth += 1;
        }
        // The depth limit is reached with pieces the encoder still refuses: build
        // them anyway so the caller sees the encoder's own error, not a short page.
        if !frontier.is_empty() {
            for (rect, product) in frontier.iter().copied().zip(build_chunks(
                page,
                scale,
                &frontier,
                bounds,
                &mut scratch.stats,
                check,
                payloads,
            )?) {
                let scene = product?;
                self.render_chunk(
                    &scene,
                    rect,
                    target,
                    scratch,
                    batch,
                    check,
                    guard_overflow,
                )?;
                leaves += 1;
            }
        }
        Ok(leaves)
    }

    /// Draw one collected leaf into a leased scratch texture and queue its copy.
    fn render_chunk(
        &mut self,
        scene: &vello::Scene,
        (x, y, w, h): (u32, u32, u32, u32),
        target: &wgpu::Texture,
        scratch: &mut chunk::ChunkTextures,
        batch: &mut Vec<ChunkBatchItem>,
        check: &RenderCheck<'_>,
        guard_overflow: bool,
    ) -> Result<()> {
        check_current(check)?;
        let started = std::time::Instant::now();
        let lease = scratch.acquire(&self.device, w, h);
        let params = vello::RenderParams {
            base_color: Color::WHITE,
            // The scratch is rounded up to share a texture with its
            // neighbours; only the leaf's rectangle is copied out.
            width: lease.render_width,
            height: lease.render_height,
            antialiasing_method: vello::AaConfig::Area,
        };
        let rendered = if guard_overflow {
            self.renderer.render_to_texture_checked(
                &self.device,
                &self.queue,
                scene,
                &lease.view,
                &params,
            )
        } else {
            self.renderer.render_to_texture(
                &self.device,
                &self.queue,
                scene,
                &lease.view,
                &params,
            )
        }
        .context("vello chunk render");
        scratch.stats.render_us += started.elapsed().as_micros() as u64;
        scratch.stats.chunks += 1;
        rendered?;
        batch.push(ChunkBatchItem {
            scratch: lease,
            x,
            y,
            width: w,
            height: h,
        });
        #[cfg(test)]
        if let Some(checkpoint) = &self.checkpoint {
            checkpoint(RenderStage::ChunkSubmitted);
        }
        check_current(check)?;
        if batch.len() >= Self::CHUNK_BATCH {
            self.flush_chunk_batch(target, scratch, batch)?;
        }
        Ok(())
    }

    /// Copy a batch of finished leaves into their places on the page, then give
    /// their scratch back. The copies are submitted before the next leaves can
    /// draw into the same textures, so queue order protects every tile.
    fn flush_chunk_batch(
        &mut self,
        target: &wgpu::Texture,
        scratch: &mut chunk::ChunkTextures,
        batch: &mut Vec<ChunkBatchItem>,
    ) -> Result<()> {
        if batch.is_empty() {
            return Ok(());
        }
        let mut encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("kitab chunk copies"),
            });
        for item in batch.iter() {
            encoder.copy_texture_to_texture(
                wgpu::TexelCopyTextureInfo {
                    texture: &item.scratch.texture,
                    mip_level: 0,
                    origin: wgpu::Origin3d::ZERO,
                    aspect: wgpu::TextureAspect::All,
                },
                wgpu::TexelCopyTextureInfo {
                    texture: target,
                    mip_level: 0,
                    origin: wgpu::Origin3d {
                        x: item.x,
                        y: item.y,
                        z: 0,
                    },
                    aspect: wgpu::TextureAspect::All,
                },
                wgpu::Extent3d {
                    width: item.width,
                    height: item.height,
                    depth_or_array_layers: 1,
                },
            );
        }
        self.queue.submit(Some(encoder.finish()));
        for item in batch.drain(..) {
            scratch.release(item.scratch);
        }
        Ok(())
    }

    /// Keep a finished texture until the budget or the window lets it go.
    fn register_page(
        &mut self,
        handle: u64,
        shared: interop::SharedTexture,
        width: u32,
        height: u32,
        channels: u64,
    ) {
        let bytes = u64::from(width) * u64::from(height) * channels;
        self.pages.insert(handle, shared);
        self.page_bytes.insert(handle, bytes);
        self.page_tokens
            .insert(handle, NEXT_TEXTURE_TOKEN.fetch_add(1, Ordering::Relaxed));
        self.order.push_back(handle);
        self.made_at.insert(handle, std::time::Instant::now());
        self.texture_bytes += bytes;
        self.evict_old_pages();
    }

    /// Drop the oldest page textures while the GPU memory this renderer holds is
    /// over [`Self::TEXTURE_BUDGET`].
    ///
    /// The window's Direct3D 11 atlas keeps its own reference to anything it has
    /// already opened, so a texture that is still on screen stays valid; only
    /// ones nobody opened (or that were evicted after the atlas dropped them) go.
    fn evict_old_pages(&mut self) {
        let budget = Self::budget();
        self.trim_pages(budget, Self::TEXTURE_CAP.max(budget));
    }

    fn trim_pages(&mut self, budget: u64, cap: u64) {
        // Scan once, skipping fresh handles while under the burst cap. The old
        // second pass forced all young textures out at the soft target, making
        // EVICT_GRACE ineffective exactly during the zoom bursts it protects.
        let mut left = self.order.len();
        let newest = self.order.back().copied();
        while self.texture_bytes > budget && left > 0 {
            left -= 1;
            let Some(handle) = self.order.pop_front() else {
                break;
            };
            let young = self
                .made_at
                .get(&handle)
                .is_some_and(|made| made.elapsed() < Self::EVICT_GRACE);
            if Some(handle) == newest || (young && self.texture_bytes <= cap) {
                self.order.push_back(handle);
                continue;
            }
            if let Some(texture) = self.pages.remove(&handle) {
                self.made_at.remove(&handle);
                self.page_tokens.remove(&handle);
                let bytes = self
                    .page_bytes
                    .remove(&handle)
                    .unwrap_or_else(|| u64::from(texture.width) * u64::from(texture.height) * 4);
                self.texture_bytes = self.texture_bytes.saturating_sub(bytes);
            }
        }
    }

    /// Allocation identity of a renderer-owned texture. The token is unique
    /// across releases and renderer instances, unlike a Windows NT handle.
    pub fn page_token(&self, image: &PageImage) -> Option<u64> {
        let texture = self.pages.get(&image.handle)?;
        if texture.width != image.width || texture.height != image.height {
            return None;
        }
        self.page_tokens.get(&image.handle).copied()
    }

    /// Re-publish an already completed texture only if this exact allocation
    /// remains alive. Renew the first-import grace and LRU position because the
    /// window may need to import it again after dropping its previous image.
    pub fn touch_page(&mut self, image: &PageImage, token: u64) -> bool {
        if self.page_token(image) != Some(token) {
            return false;
        }
        self.order.retain(|handle| *handle != image.handle);
        self.order.push_back(image.handle);
        self.made_at.insert(image.handle, std::time::Instant::now());
        true
    }

    /// How many times pixels were copied back to the CPU. The display path must
    /// keep this at zero; only tests and diagnostics raise it.
    pub fn readbacks(&self) -> u64 {
        self.readbacks
    }

    /// Give back everything the pages left behind, keeping the device and the
    /// pipelines.
    ///
    /// The page textures are the part that grows with use; the device plus
    /// vello's pipelines cost a fixed 58 MB and take ~0.6 s to open. Dropping
    /// the whole renderer also leaks ~112 process handles inside wgpu's
    /// Direct3D 12 backend on every lifecycle (D28 probe `renderer_cycles`), so
    /// an idle reader releases the textures and keeps the device. Returns how
    /// many bytes of page texture were let go, for the trace.
    pub fn release_textures(&mut self) -> u64 {
        let freed = self.texture_bytes;
        self.pages.clear();
        self.page_bytes.clear();
        self.page_tokens.clear();
        self.order.clear();
        self.made_at.clear();
        self.texture_bytes = 0;
        // A page of ink on paper is drawn into this first: it is page-sized.
        self.mask_scratch = None;
        // Let the driver actually free them now rather than at the next submit.
        let _ = self.device.poll(wgpu::PollType::Wait {
            submission_index: None,
            timeout: None,
        });
        freed
    }

    /// How much GPU memory the page textures hold, in bytes.
    pub fn texture_bytes(&self) -> u64 {
        self.texture_bytes
    }

    /// How many page textures are held. Each one is also opened by the window's
    /// atlas, so this is half of what the process keeps alive.
    pub fn page_count(&self) -> usize {
        self.pages.len()
    }

    /// Render and copy the pixels back. **Tests only**: the window never does
    /// this (that is the whole point of the shared texture).
    pub fn render_page_pixels(
        &mut self,
        page: &PageScene,
        scale: f64,
    ) -> Result<(u32, u32, Vec<u8>)> {
        let image = self.render_page(page, scale)?;
        let pixels = self.read_pixels(&image)?;
        Ok((image.width, image.height, pixels))
    }

    /// Render one tile and copy the pixels back. **Probes only**
    /// (`examples/tile_probe.rs`), so a culled tile can be compared with the
    /// CPU's.
    pub fn render_page_pixels_tile(
        &mut self,
        page: &PageScene,
        scale: f64,
        origin: (u32, u32),
        size: (u32, u32),
        bounds: Option<&[Option<Rect>]>,
    ) -> Result<(u32, u32, Vec<u8>)> {
        let image = self.render_tile(page, scale, origin, size, bounds)?;
        let pixels = self.read_pixels(&image)?;
        Ok((image.width, image.height, pixels))
    }

    /// Render an already-built vello scene and copy the pixels back.
    ///
    /// **Probes only** (`examples/mask_probe.rs`): the display path always goes
    /// through [`Self::render_page`], which builds the scene itself.
    pub fn render_scene_pixels(
        &mut self,
        scene: &vello::Scene,
        width: u32,
        height: u32,
    ) -> Result<(u32, u32, Vec<u8>)> {
        let image = self.render_scene_into_checked(scene, width.max(1), height.max(1), &|| true)?;
        let pixels = self.read_pixels(&image)?;
        Ok((image.width, image.height, pixels))
    }

    /// Read one page texture back as RGBA8 rows (premultiplied, as vello writes it).
    pub fn read_pixels(&mut self, image: &PageImage) -> Result<Vec<u8>> {
        self.read_channels(image, 4)
    }

    /// Read a page of coverage back, one byte per pixel (tests only).
    pub fn read_mask(&mut self, image: &PageImage) -> Result<Vec<u8>> {
        self.read_channels(image, 1)
    }

    fn read_channels(&mut self, image: &PageImage, channels: u32) -> Result<Vec<u8>> {
        self.readbacks += 1;
        let shared = self
            .pages
            .get(&image.handle)
            .context("no such page texture")?;
        let bytes_per_row = image.width * channels;
        let padded_row = bytes_per_row.div_ceil(256) * 256;
        let buffer = self.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("kitab page readback"),
            size: u64::from(padded_row) * u64::from(image.height),
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        let mut encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("kitab page readback"),
            });
        encoder.copy_texture_to_buffer(
            wgpu::TexelCopyTextureInfo {
                texture: &shared.texture,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            wgpu::TexelCopyBufferInfo {
                buffer: &buffer,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(padded_row),
                    rows_per_image: Some(image.height),
                },
            },
            wgpu::Extent3d {
                width: image.width,
                height: image.height,
                depth_or_array_layers: 1,
            },
        );
        self.queue.submit([encoder.finish()]);

        let slice = buffer.slice(..);
        let (sender, receiver) = std::sync::mpsc::channel();
        slice.map_async(wgpu::MapMode::Read, move |result| {
            let _ = sender.send(result);
        });
        let _ = self.device.poll(wgpu::PollType::Wait {
            submission_index: None,
            timeout: None,
        });
        receiver
            .recv()
            .context("the readback never completed")?
            .context("mapping the readback buffer")?;

        let mapped = slice
            .get_mapped_range()
            .map_err(|error| anyhow::anyhow!("map range: {error:?}"))?;
        let mut pixels = Vec::with_capacity((bytes_per_row * image.height) as usize);
        for row in 0..image.height {
            let start = (row * padded_row) as usize;
            pixels.extend_from_slice(&mapped[start..start + bytes_per_row as usize]);
        }
        drop(mapped);
        buffer.unmap();
        Ok(pixels)
    }

    /// Drop every page texture handed out so far (the window's atlas keeps its
    /// own reference to the ones it already opened).
    pub fn clear(&mut self) {
        self.pages.clear();
        self.page_bytes.clear();
        self.page_tokens.clear();
        self.order.clear();
        self.made_at.clear();
        self.texture_bytes = 0;
    }
}

#[cfg(test)]
mod cancellation_tests;

#[cfg(test)]
mod texture_budget_tests {
    use super::{GpuRenderer, interop};

    #[test]
    fn cached_page_touch_renews_grace_and_rejects_recycled_allocations() {
        let mut renderer = GpuRenderer::new().expect("a Direct3D 12 adapter");
        let mut images = Vec::new();
        for _ in 0..2 {
            let texture = interop::create_shared_texture(renderer.device(), 512, 512)
                .expect("a shared texture");
            let handle = texture.handle;
            renderer.register_page(handle, texture, 512, 512, 4);
            images.push(super::PageImage {
                handle,
                width: 512,
                height: 512,
                mask: None,
            });
        }
        let first = images[0];
        let token = renderer.page_token(&first).unwrap();
        let expired = std::time::Instant::now() - GpuRenderer::EVICT_GRACE;
        for made in renderer.made_at.values_mut() {
            *made = expired;
        }
        assert!(renderer.touch_page(&first, token));
        assert_eq!(renderer.order.back(), Some(&first.handle));
        assert!(renderer.made_at[&first.handle].elapsed() < GpuRenderer::EVICT_GRACE);
        assert_eq!(renderer.page_count(), 2);
        renderer.trim_pages(1024 * 1024, 2 * 1024 * 1024);
        assert_eq!(renderer.page_count(), 1);
        assert_eq!(renderer.page_token(&first), Some(token));
        assert!(renderer.page_token(&images[1]).is_none());
        assert!(!renderer.touch_page(&first, token.wrapping_add(1)));
        renderer.release_textures();
        assert!(!renderer.touch_page(&first, token));
        let texture = interop::create_shared_texture(renderer.device(), 512, 512)
            .expect("a replacement texture");
        let handle = texture.handle;
        renderer.register_page(handle, texture, 512, 512, 4);
        let replacement = super::PageImage { handle, ..first };
        assert_ne!(renderer.page_token(&replacement), Some(token));
        assert!(!renderer.touch_page(&replacement, token));
        assert_eq!(renderer.readbacks(), 0);
        renderer.clear();
        assert!(renderer.page_token(&replacement).is_none());
    }

    #[test]
    fn grace_then_cap_then_expiry_preserves_the_latest_handle() {
        let mut renderer = GpuRenderer::new().expect("a Direct3D 12 adapter");
        let mut handles = Vec::new();
        for _ in 0..3 {
            let texture = interop::create_shared_texture(renderer.device(), 512, 512)
                .expect("a 1 MiB shared texture");
            let handle = texture.handle;
            handles.push(handle);
            renderer.register_page(handle, texture, 512, 512, 4);
        }
        // Force pressure without changing the environment or waiting two seconds.
        renderer.trim_pages(1024 * 1024, 4 * 1024 * 1024);
        assert_eq!(renderer.page_count(), 3);
        assert!(
            handles
                .iter()
                .all(|handle| renderer.pages.contains_key(handle))
        );

        renderer.trim_pages(1024 * 1024, 2 * 1024 * 1024);
        assert_eq!(renderer.page_count(), 2, "the burst cap may override grace");
        let newest = *handles.last().unwrap();
        assert!(renderer.pages.contains_key(&newest));

        let expired = std::time::Instant::now() - GpuRenderer::EVICT_GRACE;
        for made in renderer.made_at.values_mut() {
            *made = expired;
        }
        renderer.trim_pages(1024 * 1024, 2 * 1024 * 1024);
        assert_eq!(renderer.page_count(), 1);
        assert_eq!(renderer.texture_bytes(), 1024 * 1024);
        assert!(renderer.pages.contains_key(&newest));

        // The newest result must reach the caller alive even if larger than cap.
        renderer.trim_pages(1, 1);
        assert_eq!(renderer.page_count(), 1);
        renderer.release_textures();
        assert_eq!(renderer.page_count(), 0);
        assert_eq!(renderer.texture_bytes(), 0);
    }
}

#[cfg(test)]
mod rotation_transform_tests {
    use super::{quarter_turn, rotated_device_size, tile_page_area};
    use vello::kurbo::{Affine, Point};

    #[test]
    fn clockwise_quarter_turns_map_page_corners_to_rotated_bounds() {
        let (width, height) = (100.0, 200.0);
        for (degrees, expected) in [
            (0, [(0.0, 0.0), (100.0, 0.0), (100.0, 200.0), (0.0, 200.0)]),
            (90, [(200.0, 0.0), (200.0, 100.0), (0.0, 100.0), (0.0, 0.0)]),
            (
                180,
                [(100.0, 200.0), (0.0, 200.0), (0.0, 0.0), (100.0, 0.0)],
            ),
            (
                270,
                [(0.0, 100.0), (0.0, 0.0), (200.0, 0.0), (200.0, 100.0)],
            ),
        ] {
            let transform = quarter_turn(width, height, degrees).unwrap();
            for ((x, y), (ex, ey)) in [(0.0, 0.0), (width, 0.0), (width, height), (0.0, height)]
                .into_iter()
                .zip(expected)
            {
                let point = transform * Point::new(x, y);
                assert!(
                    (point.x - ex).abs() < 1e-9 && (point.y - ey).abs() < 1e-9,
                    "rotation={degrees} ({x},{y}) -> ({},{}) expected ({ex},{ey})",
                    point.x,
                    point.y
                );
            }
        }
        assert!(quarter_turn(width, height, 45).is_err());
    }

    #[test]
    fn rotated_target_dimensions_follow_quarter_turn() {
        let page = kitab_pdf_scene::PageScene {
            width: 101.0,
            height: 203.0,
            items: Vec::new(),
        };
        for (degrees, expected) in [
            (0, (151, 303)),
            (90, (303, 151)),
            (180, (151, 303)),
            (270, (303, 151)),
            (450, (303, 151)),
        ] {
            assert_eq!(
                rotated_device_size(&page, 1.495, degrees).unwrap(),
                expected
            );
        }
    }

    #[test]
    fn inverse_tile_bounds_cover_padded_device_corners_for_every_turn() {
        let (page_w, page_h) = (300.0, 500.0);
        let scale = 1.37;
        let (origin_x, origin_y) = (40.0, 20.0);
        let (width, height) = (192.0, 160.0);
        for degrees in [0, 90, 180, 270] {
            let root = Affine::translate((-origin_x, -origin_y))
                * Affine::scale(scale)
                * quarter_turn(page_w, page_h, degrees).unwrap();
            let area = tile_page_area(root, (width as u32, height as u32));
            for (x, y) in [
                (-2.0, -2.0),
                (width + 2.0, -2.0),
                (width + 2.0, height + 2.0),
                (-2.0, height + 2.0),
                (width / 2.0, height / 2.0),
            ] {
                let page = root.inverse() * Point::new(x, y);
                assert!(
                    page.x >= area.x0 - 1e-9
                        && page.x <= area.x1 + 1e-9
                        && page.y >= area.y0 - 1e-9
                        && page.y <= area.y1 + 1e-9,
                    "rotation={degrees} point=({x},{y}) page=({},{}) area={area:?}",
                    page.x,
                    page.y
                );
            }
        }
    }
}
