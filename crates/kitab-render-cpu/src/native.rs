//! Rasterize a native-PDF [`PageScene`] with `vello_cpu`.
//!
//! This is the P2 counterpart of the `.hep` renderer: same backend, but the scene comes
//! from `hayro`'s `Device` callbacks instead of a pre-baked archive. Items are already in
//! page pixels with y down, so the only transform needed is a scale (plus a translation
//! when rendering a tile).

use crate::image_cache::{ImageCacheContext, ImagePixmapCache};
use kitab_pdf_scene::{FillRule, GradientKind, Item, PageScene, Paint, SceneIndex};
use std::sync::Arc;
use vello_cpu::kurbo::{Affine, BezPath, Rect};
use vello_cpu::peniko::Color;
use vello_cpu::{Pixmap, RenderContext, RenderSettings};

/// Zoom and background for a rasterized page.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SceneOptions {
    /// Device pixels per page pixel.
    pub scale: f64,
    /// Whether to fill the page with white before drawing.
    pub white_background: bool,
}

impl Default for SceneOptions {
    fn default() -> Self {
        Self {
            scale: 1.0,
            white_background: true,
        }
    }
}

/// A page-space rectangle: `(x0, y0, x1, y1)`.
pub type Region = (f64, f64, f64, f64);

/// Rasterize `page`.
pub fn render_scene(page: &PageScene, options: &SceneOptions) -> Pixmap {
    let width = (f64::from(page.width) * options.scale).round().max(1.0) as u16;
    let height = (f64::from(page.height) * options.scale).round().max(1.0) as u16;
    render_with_transform(page, options, width, height, Affine::scale(options.scale))
}

/// Rasterize one page-space `region` of `page`.
///
/// The result is `region` multiplied by the scale, which is what a tile cache wants: a
/// viewer renders fixed-size tiles and only the ones that are visible.
pub fn render_scene_region(page: &PageScene, options: &SceneOptions, region: Region) -> Pixmap {
    let (x0, y0, x1, y1) = region;
    let width = ((x1 - x0) * options.scale).round().max(1.0) as u16;
    let height = ((y1 - y0) * options.scale).round().max(1.0) as u16;
    let transform = Affine::scale(options.scale) * Affine::translate((-x0, -y0));
    render_with_transform(page, options, width, height, transform)
}

/// Rasterize with an explicit page-to-device transform and output dimensions.
/// Callers can rotate a page and translate directly to a tile without a full-page buffer.
pub fn render_with_transform(
    page: &PageScene,
    options: &SceneOptions,
    width: u16,
    height: u16,
    base: Affine,
) -> Pixmap {
    let mut pixmap = Pixmap::new(width.max(1), height.max(1));
    draw_into(
        page,
        options,
        width,
        height,
        base,
        pixmap.data_as_u8_slice_mut(),
        None,
    );
    pixmap
}

/// Rasterize with an explicit transform, reusing `page`'s premultiplied images.
///
/// `page` is the same allocation the renderer walks, so the cache can prove that
/// a hit belongs to this scene rather than to a freed allocation at the same address.
pub fn render_with_transform_cached(
    page: &Arc<PageScene>,
    options: &SceneOptions,
    width: u16,
    height: u16,
    base: Affine,
    cache: Option<&ImagePixmapCache>,
) -> Pixmap {
    let mut pixmap = Pixmap::new(width.max(1), height.max(1));
    let scope = cache.map(|cache| ImageCacheContext::new(cache, page));
    draw_into(
        page,
        options,
        width,
        height,
        base,
        pixmap.data_as_u8_slice_mut(),
        scope.as_ref(),
    );
    pixmap
}

/// Cooperative form of [`render_with_transform_cached`]: the request can leave
/// while waiting for a vello render context, before allocating or painting a tile.
pub fn render_with_transform_cached_when(
    page: &Arc<PageScene>,
    options: &SceneOptions,
    width: u16,
    height: u16,
    base: Affine,
    cache: Option<&ImagePixmapCache>,
    wanted: Option<&(dyn Fn() -> bool + Sync)>,
) -> Option<Pixmap> {
    if wanted.is_some_and(|wanted| !wanted()) {
        return None;
    }
    let mut pixmap = Pixmap::new(width.max(1), height.max(1));
    let scope = cache.map(|cache| ImageCacheContext::new(cache, page));
    if !draw_into_when(
        page,
        options,
        width,
        height,
        base,
        pixmap.data_as_u8_slice_mut(),
        scope.as_ref(),
        wanted,
    ) {
        return None;
    }
    Some(pixmap)
}

/// CPU tile fallback using the same immutable spatial index as the GPU path.
/// `base` may include a quarter-turn; the query maps two pixels of output
/// antialias padding back into page space, so rotated and fractional tiles are
/// bounded conservatively. Unknown/malformed indexes use the old full path.
pub fn render_with_transform_indexed_cached(
    page: &Arc<PageScene>,
    options: &SceneOptions,
    width: u16,
    height: u16,
    base: Affine,
    cache: Option<&ImagePixmapCache>,
    index: &SceneIndex,
) -> Pixmap {
    render_with_transform_indexed_cached_when(
        page, options, width, height, base, cache, index, None,
    )
    .expect("an uncancelled render always produces a pixmap")
}

/// Indexed tile entry point with cooperative cancellation while waiting for a
/// render context. Once admitted, the vello draw still completes normally.
#[allow(clippy::too_many_arguments)]
pub fn render_with_transform_indexed_cached_when(
    page: &Arc<PageScene>,
    options: &SceneOptions,
    width: u16,
    height: u16,
    base: Affine,
    cache: Option<&ImagePixmapCache>,
    index: &SceneIndex,
    wanted: Option<&(dyn Fn() -> bool + Sync)>,
) -> Option<Pixmap> {
    if wanted.is_some_and(|wanted| !wanted()) {
        return None;
    }
    let mut pixmap = Pixmap::new(width.max(1), height.max(1));
    let inverse = base.inverse();
    let device = Rect::new(-2.0, -2.0, f64::from(width) + 2.0, f64::from(height) + 2.0);
    let area = inverse.transform_rect_bbox(device);
    let finite = [area.x0, area.y0, area.x1, area.y1]
        .iter()
        .all(|value| value.is_finite());
    let planned = finite.then(|| index.plan(page, area)).flatten();
    // The page can contain >100,000 items while an indexed 512px tile plans
    // only the subset that intersects it. Pick workers from the work this
    // tile will actually paint, not from the whole page.
    let effective_items = planned
        .as_ref()
        .map_or(page.items.len(), |items| items.len());
    let settings = render_settings_for_work(effective_items, width, height, true);
    let scope = cache.map(|cache| ImageCacheContext::new(cache, page));
    let painted = draw_into_with_settings(
        page,
        options,
        width,
        height,
        base,
        pixmap.data_as_u8_slice_mut(),
        settings,
        scope.as_ref(),
        planned.as_deref(),
        wanted,
    );
    painted.then_some(pixmap)
}

/// Pick workers from the work on this render, rather than starting a pool for every tile.
/// `KITAB_PDF_CPU_THREADS=1` keeps the serial reference path available for profiling.
fn render_settings(page: &PageScene, width: u16, height: u16) -> RenderSettings {
    render_settings_for_work(page.items.len(), width, height, false)
}

fn render_settings_for_work(
    items: usize,
    width: u16,
    height: u16,
    indexed_tile: bool,
) -> RenderSettings {
    let available = std::thread::available_parallelism()
        .map_or(1, usize::from)
        .min(255);
    let requested = std::env::var("KITAB_PDF_CPU_THREADS")
        .ok()
        .and_then(|value| value.parse::<usize>().ok());
    let pixels = u64::from(width) * u64::from(height);
    // Four workers beat 8/12/24 on the measured 8P+16E host. Very large item
    // lists with few output pixels are scene-bound and became slower with a
    // pool: the historical 232,951-item ZZZ4 page at 484,704 pixels was 282 ms
    // serial vs 358 ms with four workers (2.08 px/item). The current 101,149-
    // item page at the same resolution is 210 ms serial vs about 170 ms with
    // four workers at 1.0x (4.79 px/item), and about 27-29 ms at scales >= 1.31.
    // Keep the guard only below four output pixels per item instead of
    // rejecting every list with 100,000 items.
    let useful_parallelism = if indexed_tile {
        useful_tile_parallelism(items, pixels)
    } else {
        useful_parallelism(items, pixels)
    };
    let workers = requested.map_or_else(
        || {
            if useful_parallelism {
                available.min(4)
            } else {
                0
            }
        },
        |workers| workers.min(available),
    );
    RenderSettings {
        num_threads: if workers > 1 { workers as u16 } else { 0 },
        ..RenderSettings::default()
    }
}

fn useful_parallelism(items: usize, pixels: u64) -> bool {
    let enough_work = pixels >= 1_000_000 || (pixels >= 400_000 && items >= 512);
    enough_work && (items < 100_000 || pixels >= (items as u64).saturating_mul(4))
}

/// Indexed 512px tiles have 262,144 pixels, below the whole-page work floor,
/// but their planned item list is usually much smaller than the page. Measured
/// on ZZZ4 p7: a 96,736-item tile was 69.5 ms serial vs 27.1 ms with four
/// workers; 932 items 1.39 vs 1.09 ms; 365 items regressed 0.80 -> 0.90 ms,
/// and tiles under 100 items regressed 0.65 -> 0.96 ms. Keep the same
/// 512-item and 200k-pixel floors, and cap at 100k effective items.
fn useful_tile_parallelism(items: usize, pixels: u64) -> bool {
    pixels >= 200_000 && items >= 512 && items < 100_000
}

#[cfg(test)]
mod thread_policy_tests {
    use super::{useful_parallelism, useful_tile_parallelism};

    #[test]
    fn huge_item_lists_need_enough_pixels_per_item() {
        // Historical dense list (232,951 items / 484,704 pixels): serial won.
        assert!(!useful_parallelism(232_951, 484_704));
        // Current ZZZ4 page 7 (101,149 items): parallel pays from 1x upward.
        assert!(useful_parallelism(101_149, 484_704));
        assert!(useful_parallelism(101_149, 832_476));
        assert!(useful_parallelism(101_149, 1_938_816));
        assert!(!useful_parallelism(101_149, 399_999));
    }

    #[test]
    fn smaller_and_sparse_pages_keep_the_existing_rules() {
        assert!(useful_parallelism(1_825, 500_990));
        assert!(!useful_parallelism(500, 400_000));
        assert!(useful_parallelism(50, 8_034_080));
        assert!(useful_parallelism(100_000, 400_000));
        assert!(!useful_parallelism(100_000, 399_999));
        assert!(useful_parallelism(99_999, 400_000));
        assert!(!useful_parallelism(250_000, 999_999));
        assert!(useful_parallelism(250_000, 1_000_000));
    }

    #[test]
    fn indexed_tiles_use_their_effective_item_count() {
        // ZZZ4 p7 512px tiles at 262,144 output pixels.
        assert!(useful_tile_parallelism(96_736, 262_144));
        assert!(useful_tile_parallelism(932, 262_144));
        assert!(!useful_tile_parallelism(365, 262_144));
        assert!(!useful_tile_parallelism(64, 262_144));
        assert!(!useful_tile_parallelism(512, 199_999));
        assert!(useful_tile_parallelism(512, 200_000));
        assert!(!useful_tile_parallelism(100_000, 262_144));
    }
}

struct CachedRenderer {
    context: RenderContext,
    resources: vello_cpu::Resources,
    idle_since: std::time::Instant,
}

// vello owns a private worker pool per context. A small fallback pool allows two
// bounded medium CPU draws to overlap without creating a pool per request. Large
// output still runs one at a time. Serial and mask contexts stay outside this pool;
// mask contents are drawn synchronously inside their owning page context.
const MAX_FALLBACK_CONTEXTS: usize = 2;
const SECOND_CONTEXT_MAX_PIXELS: u64 = 1_000_000;
const SECOND_CONTEXT_IDLE_RETENTION: std::time::Duration = std::time::Duration::from_secs(2);

#[derive(Default)]
struct ParallelRenderers {
    idle: Vec<CachedRenderer>,
    active: usize,
}

static PARALLEL_RENDERERS: std::sync::Mutex<ParallelRenderers> =
    std::sync::Mutex::new(ParallelRenderers {
        idle: Vec::new(),
        active: 0,
    });
static PARALLEL_RENDERERS_CHANGED: std::sync::Condvar = std::sync::Condvar::new();

struct ActiveRenderer;

impl Drop for ActiveRenderer {
    fn drop(&mut self) {
        let mut pool = PARALLEL_RENDERERS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        pool.active -= 1;
        PARALLEL_RENDERERS_CHANGED.notify_all();
    }
}

fn renderer_matches(renderer: &CachedRenderer, settings: &RenderSettings) -> bool {
    let current = renderer.context.render_settings();
    current.num_threads == settings.num_threads
        && std::mem::discriminant(&current.level) == std::mem::discriminant(&settings.level)
}

fn shrink_idle_renderers(pool: &mut ParallelRenderers) {
    // Keep one hot primary as before. A second context is a burst resource, not
    // a permanent increase in the process's thread-pool footprint.
    if pool.idle.len() <= 1 {
        return;
    }
    let newest = pool
        .idle
        .iter()
        .enumerate()
        .max_by_key(|(_, renderer)| renderer.idle_since)
        .map(|(index, _)| index)
        .unwrap_or(0);
    let mut index = 0;
    pool.idle.retain(|renderer| {
        let keep = index == newest || renderer.idle_since.elapsed() < SECOND_CONTEXT_IDLE_RETENTION;
        index += 1;
        keep
    });
}

fn take_parallel_renderer(
    width: u16,
    height: u16,
    settings: RenderSettings,
    wanted: Option<&(dyn Fn() -> bool + Sync)>,
) -> Option<(CachedRenderer, ActiveRenderer)> {
    let pixels = u64::from(width) * u64::from(height);
    let limit = if pixels <= SECOND_CONTEXT_MAX_PIXELS {
        MAX_FALLBACK_CONTEXTS
    } else {
        1
    };
    let mut pool = PARALLEL_RENDERERS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    loop {
        if wanted.is_some_and(|wanted| !wanted()) {
            return None;
        }
        shrink_idle_renderers(&mut pool);
        if let Some(position) = pool
            .idle
            .iter()
            .position(|renderer| renderer_matches(renderer, &settings))
        {
            let renderer = pool.idle.swap_remove(position);
            pool.active += 1;
            return Some((renderer, ActiveRenderer));
        }
        if pool.active < limit {
            // Creating a context can allocate its vello thread pool. Hold the
            // admission lock so two cold callers cannot create an unbounded set.
            // Only an incompatible idle context could be present here; drop it
            // rather than retaining capacity for more than one configuration.
            pool.idle.clear();
            let renderer = CachedRenderer {
                context: RenderContext::new_with(width, height, settings),
                resources: vello_cpu::Resources::new(),
                idle_since: std::time::Instant::now(),
            };
            pool.active += 1;
            return Some((renderer, ActiveRenderer));
        }
        if let Some(wanted) = wanted {
            // A cancelled request must not sit in this queue ahead of a visible
            // fallback. Vello has no cancellation token once painting starts, so
            // the useful boundary is admission: poll, leave immediately, and let
            // the next live request take the slot.
            pool = PARALLEL_RENDERERS_CHANGED
                .wait_timeout(pool, std::time::Duration::from_millis(2))
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .0;
            if !wanted() {
                return None;
            }
            continue;
        }
        pool = PARALLEL_RENDERERS_CHANGED
            .wait(pool)
            .unwrap_or_else(std::sync::PoisonError::into_inner);
    }
}

fn with_context(
    width: u16,
    height: u16,
    settings: RenderSettings,
    release_masks: bool,
    wanted: Option<&(dyn Fn() -> bool + Sync)>,
    paint: impl FnOnce(&mut RenderContext, &mut vello_cpu::Resources),
) -> bool {
    if wanted.is_some_and(|wanted| !wanted()) {
        return false;
    }
    if settings.num_threads == 0 {
        let mut context = RenderContext::new_with(width, height, settings);
        paint(&mut context, &mut vello_cpu::Resources::new());
        return true;
    }
    // A context is checked out while rendering: an unwinding draw drops it and
    // releases its active slot instead of leaving half-finished state cached.
    let Some((mut renderer, active)) = take_parallel_renderer(width, height, settings, wanted)
    else {
        return false;
    };
    renderer.context.reset_and_resize(width, height);
    paint(&mut renderer.context, &mut renderer.resources);
    // The upstream bucketer resets lazily on rasterization and can retain an
    // entire page's masks after reset(). An empty 1x1 raster drops those Arcs.
    if release_masks {
        renderer.context.reset_and_resize(1, 1);
        renderer.context.flush();
        let mut empty = [0; 4];
        renderer.context.render(
            vello_cpu::PixmapMut::new(1, 1, &mut empty).unwrap(),
            &mut renderer.resources,
        );
    } else {
        renderer.context.reset();
    }
    renderer.resources.clear_images();
    renderer.idle_since = std::time::Instant::now();
    {
        let mut pool = PARALLEL_RENDERERS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // The releasing thread can outlive a waiting caller which created a new
        // context. Retain at most one configurable idle primary plus one burst.
        if pool.idle.len() < MAX_FALLBACK_CONTEXTS {
            pool.idle.push(renderer);
        }
    }
    drop(active);
    true
}

/// Render with explicit worker/SIMD settings, for reproducible performance and pixel checks.
/// `num_threads = 0` selects vello's serial dispatcher; positive values select its pool.
pub fn render_into_with_settings(
    page: &PageScene,
    options: &SceneOptions,
    buffer: &mut [u8],
    settings: RenderSettings,
) -> (u16, u16) {
    let width = (f64::from(page.width) * options.scale)
        .round()
        .clamp(1.0, 65_535.0) as u16;
    let height = (f64::from(page.height) * options.scale)
        .round()
        .clamp(1.0, 65_535.0) as u16;
    draw_into_with_settings(
        page,
        options,
        width,
        height,
        Affine::scale(options.scale),
        buffer,
        settings,
        None,
        None,
        None,
    );
    (width, height)
}

/// Draw every item of `page` into `ctx`; shared by the pixmap and buffer entry points.
fn paint_scene(
    ctx: &mut RenderContext,
    page: &PageScene,
    options: &SceneOptions,
    width: u16,
    height: u16,
    base: Affine,
    resources: &mut vello_cpu::Resources,
    cache: Option<&ImageCacheContext<'_>>,
    planned: Option<&[&Item]>,
) {
    let _ = &resources;

    if options.white_background {
        ctx.set_paint(Color::WHITE);
        ctx.fill_rect(&vello_cpu::kurbo::Rect::new(
            0.0,
            0.0,
            f64::from(width),
            f64::from(height),
        ));
    }
    if let Some(items) = planned {
        paint_items(ctx, items.iter().copied(), width, height, base, cache);
    } else {
        paint_items(ctx, &page.items, width, height, base, cache);
    }
}

/// Paint page-space items without initializing a background. Soft masks use the same
/// drawing semantics as the page, including clips, images and transparency groups.
fn paint_items<'a>(
    ctx: &mut RenderContext,
    items: impl IntoIterator<Item = &'a Item>,
    width: u16,
    height: u16,
    base: Affine,
    cache: Option<&ImageCacheContext<'_>>,
) {
    ctx.set_transform(base);
    let mut group_layers: Vec<bool> = Vec::new();
    for item in items {
        match item {
            Item::Fill { path, paint, rule } => {
                apply_paint(ctx, paint, Affine::IDENTITY, cache);
                set_fill_rule(ctx, *rule);
                ctx.fill_path(path);
            }
            Item::Stroke {
                path,
                paint,
                stroke,
                transform,
            } => {
                if stroke.width == 0.0 {
                    // PDF calls a zero width a hairline: one *device* pixel, however the
                    // CTM scales. Dash in user space, map the centreline to device space,
                    // then stroke under an identity transform so a nonuniform CTM cannot
                    // turn a 1 px hairline into an ellipse.
                    let mut centreline = BezPath::new();
                    if stroke.dash_pattern.is_empty() {
                        centreline.extend(path.elements().iter().copied());
                    } else {
                        centreline.extend(vello_cpu::kurbo::dash(
                            path.elements().iter().copied(),
                            stroke.dash_offset,
                            &stroke.dash_pattern,
                        ));
                    }
                    centreline.apply_affine(base * *transform);
                    let mut hairline = stroke.clone();
                    hairline.width = 1.0;
                    hairline.dash_pattern.clear();
                    hairline.dash_offset = 0.0;
                    ctx.set_transform(Affine::IDENTITY);
                    // The stroke geometry is now device space, so the paint must be too.
                    apply_paint(ctx, paint, base, cache);
                    ctx.set_stroke(hairline);
                    ctx.stroke_path(&centreline);
                } else {
                    ctx.set_transform(base * *transform);
                    apply_paint(ctx, paint, transform.inverse(), cache);
                    ctx.set_stroke(stroke.clone());
                    ctx.stroke_path(path);
                }
                ctx.set_transform(base);
            }
            Item::Glyph {
                outline,
                transform,
                paint,
            } => {
                ctx.set_transform(base * *transform);
                apply_paint(ctx, paint, transform.inverse(), cache);
                set_fill_rule(ctx, FillRule::NonZero);
                ctx.fill_path(outline);
                ctx.set_transform(base);
            }
            Item::Image {
                width: image_width,
                height: image_height,
                rgba,
                matrix,
            } => {
                draw_image(ctx, *image_width, *image_height, rgba, *matrix, cache);
            }
            Item::PushClip { path, rule } => {
                // Clips arrive in page space, so they use only the page-to-device map.
                ctx.set_transform(base);
                set_fill_rule(ctx, *rule);
                ctx.push_clip_path(path);
            }
            Item::PopClip => ctx.pop_clip(),
            Item::PushGroup { alpha, blend_mode } => {
                // Even alpha-one groups isolate their children's blend backdrop.
                ctx.push_layer(None, Some(pdf_blend(*blend_mode)), Some(*alpha), None, None);
                group_layers.push(true);
            }
            Item::PopGroup => {
                if group_layers.pop().unwrap_or(false) {
                    ctx.pop_layer();
                }
            }
            Item::PushMask(mask) => {
                let coverage = render_mask(mask, width, height, base, cache);
                // A PDF transparency group's mask applies to its composited
                // result. Per-path set_mask would darken overlapping glyphs
                // repeatedly and would replace, rather than nest, outer masks.
                ctx.push_mask_layer(coverage);
            }
            Item::PopMask => ctx.pop_layer(),
        }
    }
    ctx.flush();
}

/// Render a whole page straight into a caller-owned BGRA-sized buffer.
///
/// Skipping the `Pixmap` return lets the engine move the same allocation into kitab's
/// `Bitmap`, which saves a full copy of a page 鈥?96 MB at the pixel budget.
pub fn render_into(page: &PageScene, options: &SceneOptions, buffer: &mut [u8]) -> (u16, u16) {
    let width = (f64::from(page.width) * options.scale)
        .round()
        .clamp(1.0, 65_535.0) as u16;
    let height = (f64::from(page.height) * options.scale)
        .round()
        .clamp(1.0, 65_535.0) as u16;
    draw_into(
        page,
        options,
        width,
        height,
        Affine::scale(options.scale),
        buffer,
        None,
    );
    (width, height)
}

/// Whole-page entry point that reuses `page`'s premultiplied images.
pub fn render_into_cached(
    page: &Arc<PageScene>,
    options: &SceneOptions,
    buffer: &mut [u8],
    cache: &ImagePixmapCache,
) -> (u16, u16) {
    render_into_cached_when(page, options, buffer, cache, None)
        .expect("an uncancelled render always produces a bitmap")
}

/// Whole-page entry point with cooperative cancellation while waiting for a
/// parallel vello context. Returns `None` if the request was cancelled before
/// painting started; the caller must discard the buffer.
pub fn render_into_cached_when(
    page: &Arc<PageScene>,
    options: &SceneOptions,
    buffer: &mut [u8],
    cache: &ImagePixmapCache,
    wanted: Option<&(dyn Fn() -> bool + Sync)>,
) -> Option<(u16, u16)> {
    if wanted.is_some_and(|wanted| !wanted()) {
        return None;
    }
    let width = (f64::from(page.width) * options.scale)
        .round()
        .clamp(1.0, 65_535.0) as u16;
    let height = (f64::from(page.height) * options.scale)
        .round()
        .clamp(1.0, 65_535.0) as u16;
    let scope = ImageCacheContext::new(cache, page);
    if !draw_into_when(
        page,
        options,
        width,
        height,
        Affine::scale(options.scale),
        buffer,
        Some(&scope),
        wanted,
    ) {
        return None;
    }
    Some((width, height))
}

/// Render a region (a tile) into a caller-owned buffer of the region's size.
pub fn render_region_into(
    page: &PageScene,
    options: &SceneOptions,
    region: Region,
    buffer: &mut [u8],
) -> (u16, u16) {
    let (x0, y0, x1, y1) = region;
    let width = ((x1 - x0) * options.scale).round().max(1.0) as u16;
    let height = ((y1 - y0) * options.scale).round().max(1.0) as u16;
    let transform = Affine::scale(options.scale) * Affine::translate((-x0, -y0));
    draw_into(page, options, width, height, transform, buffer, None);
    (width, height)
}

/// Shared drawing loop for the pixmap and caller-owned-buffer entry points.
fn draw_into(
    page: &PageScene,
    options: &SceneOptions,
    width: u16,
    height: u16,
    base: Affine,
    buffer: &mut [u8],
    cache: Option<&ImageCacheContext<'_>>,
) {
    let _ = draw_into_when(page, options, width, height, base, buffer, cache, None);
}

fn draw_into_when(
    page: &PageScene,
    options: &SceneOptions,
    width: u16,
    height: u16,
    base: Affine,
    buffer: &mut [u8],
    cache: Option<&ImageCacheContext<'_>>,
    wanted: Option<&(dyn Fn() -> bool + Sync)>,
) -> bool {
    draw_into_with_settings(
        page,
        options,
        width,
        height,
        base,
        buffer,
        render_settings(page, width, height),
        cache,
        None,
        wanted,
    )
}

#[allow(clippy::too_many_arguments)]
fn draw_into_with_settings(
    page: &PageScene,
    options: &SceneOptions,
    width: u16,
    height: u16,
    base: Affine,
    buffer: &mut [u8],
    settings: RenderSettings,
    cache: Option<&ImageCacheContext<'_>>,
    planned: Option<&[&Item]>,
    wanted: Option<&(dyn Fn() -> bool + Sync)>,
) -> bool {
    let needed = usize::from(width) * usize::from(height) * 4;
    assert!(
        buffer.len() >= needed,
        "render target is smaller than the page"
    );
    let release_masks = settings.num_threads != 0
        && page
            .items
            .iter()
            .any(|item| matches!(item, Item::PushMask(_)));
    with_context(
        width,
        height,
        settings,
        release_masks,
        wanted,
        |ctx, resources| {
            paint_scene(
                ctx, page, options, width, height, base, resources, cache, planned,
            );
            let pixmap = vello_cpu::PixmapMut::new(width, height, &mut buffer[..needed])
                .expect("validated render target size");
            ctx.render(pixmap, resources);
        },
    )
}

/// Rasterize a soft mask into device-space coverage.
///
/// The mask uses the same page-to-device transform and item semantics as its page.
fn render_mask(
    mask: &kitab_pdf_scene::MaskScene,
    width: u16,
    height: u16,
    base: Affine,
    cache: Option<&ImageCacheContext<'_>>,
) -> vello_cpu::Mask {
    let mut ctx = RenderContext::new_with(
        width,
        height,
        RenderSettings {
            num_threads: 0,
            ..RenderSettings::default()
        },
    );
    // PDF /BC belongs to luminosity masks. Alpha masks always start transparent.
    let background = match mask.kind {
        kitab_pdf_scene::MaskKind::Luminosity => mask.background,
        kitab_pdf_scene::MaskKind::Alpha => None,
    };
    if let Some(background) = background {
        let [r, g, b, a] = background.rgba;
        ctx.set_paint(Color::from_rgba8(
            (r.clamp(0.0, 1.0) * 255.0).round() as u8,
            (g.clamp(0.0, 1.0) * 255.0).round() as u8,
            (b.clamp(0.0, 1.0) * 255.0).round() as u8,
            (a.clamp(0.0, 1.0) * 255.0).round() as u8,
        ));
        ctx.fill_rect(&vello_cpu::kurbo::Rect::new(
            0.0,
            0.0,
            f64::from(width),
            f64::from(height),
        ));
        ctx.push_layer(None, None, None, None, None);
    }
    paint_items(&mut ctx, &mask.items, width, height, base, cache);
    if background.is_some() {
        ctx.pop_layer();
    }
    let mut pixmap = Pixmap::new(width.max(1), height.max(1));
    ctx.render(pixmap.as_mut(), &mut vello_cpu::Resources::new());
    let coverage = match mask.kind {
        kitab_pdf_scene::MaskKind::Luminosity => vello_cpu::Mask::new_luminance(&pixmap),
        kitab_pdf_scene::MaskKind::Alpha => vello_cpu::Mask::new_alpha(&pixmap),
    };
    if let Some(transfer) = &mask.transfer {
        let mut samples = Vec::with_capacity(usize::from(width) * usize::from(height));
        for y in 0..height {
            for x in 0..width {
                samples.push(transfer[usize::from(coverage.sample(x, y))]);
            }
        }
        vello_cpu::Mask::from_parts(samples, width, height)
    } else {
        coverage
    }
}

fn pdf_blend(mode: kitab_pdf_scene::BlendMode) -> vello_cpu::peniko::BlendMode {
    use kitab_pdf_scene::BlendMode as Pdf;
    use vello_cpu::peniko::Mix;
    match mode {
        Pdf::Normal => Mix::Normal,
        Pdf::Multiply => Mix::Multiply,
        Pdf::Screen => Mix::Screen,
        Pdf::Overlay => Mix::Overlay,
        Pdf::Darken => Mix::Darken,
        Pdf::Lighten => Mix::Lighten,
        Pdf::ColorDodge => Mix::ColorDodge,
        Pdf::ColorBurn => Mix::ColorBurn,
        Pdf::HardLight => Mix::HardLight,
        Pdf::SoftLight => Mix::SoftLight,
        Pdf::Difference => Mix::Difference,
        Pdf::Exclusion => Mix::Exclusion,
        Pdf::Hue => Mix::Hue,
        Pdf::Saturation => Mix::Saturation,
        Pdf::Color => Mix::Color,
        Pdf::Luminosity => Mix::Luminosity,
    }
    .into()
}

fn set_fill_rule(ctx: &mut RenderContext, rule: FillRule) {
    ctx.set_fill_rule(match rule {
        FillRule::NonZero => vello_cpu::peniko::Fill::NonZero,
        FillRule::EvenOdd => vello_cpu::peniko::Fill::EvenOdd,
    });
}

fn apply_paint(
    ctx: &mut RenderContext,
    paint: &Paint,
    page_to_local: Affine,
    cache: Option<&ImageCacheContext<'_>>,
) {
    ctx.reset_paint_transform();
    match paint {
        Paint::Solid(color) => {
            let [r, g, b, a] = color.rgba;
            ctx.set_paint(Color::from_rgba8(
                (r.clamp(0.0, 1.0) * 255.0).round() as u8,
                (g.clamp(0.0, 1.0) * 255.0).round() as u8,
                (b.clamp(0.0, 1.0) * 255.0).round() as u8,
                (a.clamp(0.0, 1.0) * 255.0).round() as u8,
            ));
        }
        Paint::Gradient(gradient) => {
            use vello_cpu::peniko::color::{AlphaColor, DynamicColor};
            use vello_cpu::peniko::{ColorStop, ColorStops, Extend, Gradient};

            let stops: Vec<ColorStop> = gradient
                .stops
                .iter()
                .map(|stop| {
                    let [r, g, b, a] = stop.color.rgba;
                    let color = AlphaColor::from_rgba8(
                        (r.clamp(0.0, 1.0) * 255.0).round() as u8,
                        (g.clamp(0.0, 1.0) * 255.0).round() as u8,
                        (b.clamp(0.0, 1.0) * 255.0).round() as u8,
                        (a.clamp(0.0, 1.0) * 255.0).round() as u8,
                    );
                    ColorStop {
                        offset: stop.offset,
                        color: DynamicColor::from_alpha_color(color),
                    }
                })
                .collect();
            let mut scene_gradient = match gradient.kind {
                GradientKind::Linear { start, end } => {
                    Gradient::new_linear((start[0], start[1]), (end[0], end[1]))
                }
                GradientKind::Radial {
                    start_center,
                    start_radius,
                    end_center,
                    end_radius,
                } => Gradient::new_two_point_radial(
                    (start_center[0], start_center[1]),
                    start_radius,
                    (end_center[0], end_center[1]),
                    end_radius,
                ),
            };
            scene_gradient.stops = ColorStops::from(stops.as_slice());
            scene_gradient.extend = if gradient.repeat {
                Extend::Repeat
            } else {
                Extend::Pad
            };
            ctx.set_paint(scene_gradient);
        }
        Paint::Image {
            width,
            height,
            rgba,
            matrix,
        } => set_image_paint(ctx, *width, *height, rgba, *matrix, cache),
    }
    if !matches!(paint, Paint::Solid(_)) {
        // Geometry is local, but gradients and image matrices are already in page space.
        ctx.set_paint_transform(page_to_local * *ctx.paint_transform());
    }
}

/// Point the context at an image paint whose pixels map onto the page through `matrix`.
fn set_image_paint(
    ctx: &mut RenderContext,
    width: u32,
    height: u32,
    rgba: &[u8],
    matrix: [f32; 6],
    cache: Option<&ImageCacheContext<'_>>,
) {
    let (width, height) = (width.max(1) as u16, height.max(1) as u16);
    let pixmap = cache.map_or_else(
        || std::sync::Arc::new(crate::image_cache::prepared_pixmap(width, height, rgba)),
        |cache| cache.pixmap(u32::from(width), u32::from(height), rgba),
    );

    let brush = vello_cpu::peniko::ImageBrush {
        image: vello_cpu::ImageSource::Pixmap(pixmap),
        sampler: vello_cpu::peniko::ImageSampler::default()
            .with_extend(vello_cpu::peniko::Extend::Pad)
            .with_quality(if kitab_pdf_scene::sampling::nearest() {
                vello_cpu::peniko::ImageQuality::Low
            } else {
                vello_cpu::peniko::ImageQuality::Medium
            }),
    };
    // The scene matrix maps image pixels onto the page, which is exactly the paint
    // transform the sampler wants; vello composes it with the current CTM itself.
    let paint_transform = Affine::new([
        f64::from(matrix[0]),
        f64::from(matrix[1]),
        f64::from(matrix[2]),
        f64::from(matrix[3]),
        f64::from(matrix[4]),
        f64::from(matrix[5]),
    ]);
    ctx.set_paint_transform(paint_transform);
    ctx.set_paint(brush);
}

fn draw_image(
    ctx: &mut RenderContext,
    width: u32,
    height: u32,
    rgba: &[u8],
    matrix: [f32; 6],
    cache: Option<&ImageCacheContext<'_>>,
) {
    let (width, height) = (width.max(1), height.max(1));
    set_image_paint(ctx, width, height, rgba, matrix, cache);
    let (w, h) = (f64::from(width), f64::from(height));
    let mut quad = BezPath::new();
    for (corner, (x, y)) in [(0.0, 0.0), (w, 0.0), (w, h), (0.0, h)].iter().enumerate() {
        let px = f64::from(matrix[0]) * x + f64::from(matrix[2]) * y + f64::from(matrix[4]);
        let py = f64::from(matrix[1]) * x + f64::from(matrix[3]) * y + f64::from(matrix[5]);
        if corner == 0 {
            quad.move_to((px, py));
        } else {
            quad.line_to((px, py));
        }
    }
    quad.close_path();
    set_fill_rule(ctx, FillRule::NonZero);
    ctx.fill_path(&quad);
    ctx.reset_paint_transform();
}

#[cfg(test)]
mod fallback_pool_tests {
    use super::*;
    use std::sync::mpsc;
    static TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn settings() -> RenderSettings {
        RenderSettings {
            num_threads: 4,
            ..RenderSettings::default()
        }
    }

    fn paint(_: &mut RenderContext, _: &mut vello_cpu::Resources) {
        std::thread::sleep(std::time::Duration::from_millis(100));
    }

    #[test]
    fn two_medium_contexts_overlap_then_expire_the_burst_slot() {
        let _serial = TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (entered, arrivals) = mpsc::channel();
        std::thread::scope(|scope| {
            for _ in 0..2 {
                let entered = entered.clone();
                scope.spawn(move || {
                    with_context(800, 1000, settings(), false, None, |ctx, resources| {
                        entered.send(()).unwrap();
                        paint(ctx, resources);
                    });
                });
            }
            drop(entered);
            for index in 0..2 {
                arrivals
                    .recv_timeout(std::time::Duration::from_secs(2))
                    .unwrap_or_else(|_| panic!("context {index} did not enter concurrently"));
            }
        });
        {
            let pool = PARALLEL_RENDERERS.lock().unwrap();
            assert_eq!(pool.active, 0);
            assert_eq!(pool.idle.len(), 2, "burst high-water is two contexts");
        }
        std::thread::sleep(SECOND_CONTEXT_IDLE_RETENTION + std::time::Duration::from_millis(100));
        with_context(800, 1000, settings(), false, None, |_, _| {
            let pool = PARALLEL_RENDERERS.lock().unwrap();
            assert_eq!(pool.active, 1);
            assert_eq!(pool.idle.len(), 0, "expired idle burst context was dropped");
        });
        {
            let pool = PARALLEL_RENDERERS.lock().unwrap();
            assert_eq!(pool.active, 0);
            assert_eq!(pool.idle.len(), 1, "one hot context remains reusable");
        }
    }

    #[test]
    fn large_output_stays_exclusive_even_with_an_idle_primary() {
        let _serial = TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (entered, arrivals) = mpsc::channel();
        std::thread::scope(|scope| {
            for _ in 0..2 {
                let entered = entered.clone();
                scope.spawn(move || {
                    with_context(1600, 1200, settings(), false, None, |ctx, resources| {
                        entered.send(()).unwrap();
                        paint(ctx, resources);
                    });
                });
            }
            drop(entered);
            assert!(
                arrivals
                    .recv_timeout(std::time::Duration::from_millis(400))
                    .is_ok()
            );
            assert!(
                arrivals
                    .recv_timeout(std::time::Duration::from_millis(40))
                    .is_err(),
                "the second large context must wait for the first to finish"
            );
        });
    }

    #[test]
    fn cancelled_waiter_leaves_the_pool_queue_without_painting() {
        use std::sync::atomic::{AtomicBool, Ordering};

        let _serial = TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // A >1M-pixel draw has a single slot. Hold it so the next caller must wait.
        let held = take_parallel_renderer(1600, 1200, settings(), None)
            .expect("the exclusive slot is available");
        let admitted = Arc::new(AtomicBool::new(true));
        let wanted = Arc::clone(&admitted);
        let (entered, arrivals) = mpsc::channel();
        let waiter = std::thread::spawn(move || {
            let check = move || wanted.load(Ordering::Relaxed);
            let painted = with_context(1600, 1200, settings(), false, Some(&check), |_, _| {
                entered.send(()).unwrap();
            });
            painted
        });
        std::thread::sleep(std::time::Duration::from_millis(30));
        assert!(arrivals.try_recv().is_err(), "the waiter must stay queued");
        let cancelled_at = std::time::Instant::now();
        admitted.store(false, Ordering::Relaxed);
        let painted = waiter.join().unwrap();
        assert!(
            cancelled_at.elapsed() < std::time::Duration::from_millis(250),
            "a cancelled waiter should leave the pool queue promptly"
        );
        assert!(
            !painted,
            "a cancelled waiter must not enter the paint closure"
        );
        assert!(
            arrivals.try_recv().is_err(),
            "the cancelled waiter must not paint after admission was withdrawn"
        );
        drop(held);
    }
}
