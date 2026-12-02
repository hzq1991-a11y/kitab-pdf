//! CPU rasterizer for decoded HEP scenes.
//!
//! This is the P1 renderer: it walks the draw runs in scene order and rasterizes the
//! primitives we already decode (text today, fills/strokes next) into a `Pixmap` with
//! `vello_cpu`. The same `RenderPlan` vocabulary is meant to feed the GPU backend later,
//! so the plan lives in [`plan`] and the backend only executes it.
//!
//! Coordinates: a page rect from `manifest.scene.pageRects` is `[minX, minY, maxX, maxY]`
//! in the HEPR page space (y up, pages tiled into an atlas). The device transform
//! translates the page corner to the origin and flips y.

pub mod native;

pub mod pixels;

pub mod plan;

use kitab_hep::scene::{DecodedScene, RunKind, Text};
use vello_cpu::kurbo::{Affine, BezPath, Stroke};
use vello_cpu::peniko::Color;
use vello_cpu::peniko::Fill;
use vello_cpu::{Pixmap, RenderContext, Resources};

pub use plan::{DrawItem, RenderPlan};

/// How to rasterize a page.
#[derive(Debug, Clone, Copy)]
pub struct RenderOptions {
    /// Device pixels per page unit.
    pub scale: f64,
    /// Whether to paint an opaque white background first.
    pub white_background: bool,
}

impl Default for RenderOptions {
    fn default() -> Self {
        Self {
            scale: 1.0,
            white_background: true,
        }
    }
}

/// Rasterization failure.
#[derive(Debug)]
pub enum RenderError {
    /// The requested page does not exist.
    PageOutOfRange {
        /// Requested page index.
        page: u32,
        /// Page count of the document.
        page_count: u32,
    },
    /// The page rect is degenerate at this scale.
    EmptyPage {
        /// Requested page index.
        page: u32,
    },
}

impl std::fmt::Display for RenderError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::PageOutOfRange { page, page_count } => {
                write!(f, "page {page} outside 0..{page_count}")
            }
            Self::EmptyPage { page } => write!(f, "page {page} is empty at this scale"),
        }
    }
}

impl std::error::Error for RenderError {}

/// The page rectangle in HEPR page space.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PageRect {
    /// Left edge.
    pub min_x: f64,
    /// Bottom edge (HEPR pages grow towards negative y).
    pub min_y: f64,
    /// Right edge.
    pub max_x: f64,
    /// Top edge.
    pub max_y: f64,
}

impl PageRect {
    /// Width in page units.
    pub fn width(&self) -> f64 {
        self.max_x - self.min_x
    }

    /// Height in page units.
    pub fn height(&self) -> f64 {
        self.max_y - self.min_y
    }
}

/// Page rectangle of `page`, if the manifest describes it.
pub fn page_rect(scene: &DecodedScene, page: u32) -> Option<PageRect> {
    let rects = &scene.manifest.scene.page_rects;
    let start = page as usize * 4;
    let values = rects.get(start..start + 4)?;
    Some(PageRect {
        min_x: values[0],
        min_y: values[1],
        max_x: values[2],
        max_y: values[3],
    })
}

/// Device transform that maps page space onto a `width x height` image.
///
/// Page space has y up, device space has y down, so the y axis is flipped and the page's
/// top edge (`max_y`) maps to device row 0.
pub fn device_transform(rect: PageRect, scale: f64) -> Affine {
    Affine::new([
        scale,
        0.0,
        0.0,
        -scale,
        -rect.min_x * scale,
        rect.max_y * scale,
    ])
}

/// Build the render plan of one page.
pub fn plan_page(scene: &DecodedScene, page: u32) -> Result<RenderPlan, RenderError> {
    let page_count = scene.manifest.scene.page_count;
    if page >= page_count {
        return Err(RenderError::PageOutOfRange { page, page_count });
    }
    let rect = page_rect(scene, page).ok_or(RenderError::EmptyPage { page })?;
    let mut plan = RenderPlan::new(rect);
    // Documents with nothing but text carry no draw runs: the page's text window is the
    // drawing order in that case.
    let Some(runs) = &scene.draw_runs else {
        if let Some((first, end)) = scene.manifest.scene.page_text_range(page) {
            plan.push(RunKind::Text, first, end - first, None);
        }
        return Ok(plan);
    };
    // Pages are tiled side by side in one atlas coordinate space, so every run can be
    // submitted for every page: another page's content falls outside this page's raster
    // and is clipped away. `pagePrimitiveRanges` cannot partition runs because it counts
    // primitives in paint order while run `first` values index the per-kind stores (see
    // `docs/hep-fill-stroke-format.md` trap 10).
    for run in &runs.runs {
        plan.push(run.kind, run.first, run.count, run.clip);
    }
    Ok(plan)
}

/// Rasterize `page` of `scene` on the calling thread.
pub fn render_page(
    scene: &DecodedScene,
    page: u32,
    options: &RenderOptions,
) -> Result<Pixmap, RenderError> {
    let plan = plan_page(scene, page)?;
    let rect = plan.rect;
    let width = (rect.width() * options.scale).round().max(1.0) as u16;
    let height = (rect.height() * options.scale).round().max(1.0) as u16;
    Ok(render_plan(&plan, scene, options, width, height))
}

/// Rasterize `page` in square tiles across a rayon pool.
///
/// Every tile gets its own `RenderContext` whose transform is pre-translated by the tile
/// origin, so all tiles see the page through the same mapping. This is the shape a
/// virtualized viewer wants: repaint only the tiles that changed.
pub fn render_page_tiled(
    scene: &DecodedScene,
    page: u32,
    options: &RenderOptions,
    tile_size: u16,
) -> Result<Pixmap, RenderError> {
    use rayon::prelude::*;

    let plan = plan_page(scene, page)?;
    let rect = plan.rect;
    let width = (rect.width() * options.scale).round().max(1.0) as u16;
    let height = (rect.height() * options.scale).round().max(1.0) as u16;
    let tile = tile_size.max(64) as u32;
    let columns = u32::from(width).div_ceil(tile);
    let rows = u32::from(height).div_ceil(tile);
    let tiles: Vec<(u32, u32)> = (0..columns * rows)
        .map(|index| (index % columns, index / columns))
        .collect();

    let rendered: Vec<((u16, u16), Pixmap)> = tiles
        .into_par_iter()
        .map(|(column, row)| {
            let x0 = (column * tile) as u16;
            let y0 = (row * tile) as u16;
            let tile_width = tile.min(u32::from(width - x0)) as u16;
            let tile_height = tile.min(u32::from(height - y0)) as u16;
            let transform = Affine::translate((-f64::from(x0), -f64::from(y0)));
            let pixmap =
                render_plan_with(&plan, scene, options, tile_width, tile_height, transform);
            ((x0, y0), pixmap)
        })
        .collect();

    let mut out = Pixmap::new(width.max(1), height.max(1));
    if options.white_background {
        out.data_as_u8_slice_mut().fill(255);
    }
    let stride = usize::from(width) * 4;
    for ((x0, y0), tile) in rendered {
        let tile_stride = usize::from(tile.width()) * 4;
        let source = tile.data_as_u8_slice();
        let destination = out.data_as_u8_slice_mut();
        for row in 0..usize::from(tile.height()) {
            let source_start = row * tile_stride;
            let destination_start = (usize::from(y0) + row) * stride + usize::from(x0) * 4;
            destination[destination_start..destination_start + tile_stride]
                .copy_from_slice(&source[source_start..source_start + tile_stride]);
        }
    }
    Ok(out)
}

/// Render a plan into a `width x height` pixmap; `origin_shift` is applied after the
/// page-to-device transform (used to place a tile).
fn render_plan(
    plan: &RenderPlan,
    scene: &DecodedScene,
    options: &RenderOptions,
    width: u16,
    height: u16,
) -> Pixmap {
    render_plan_with(plan, scene, options, width, height, Affine::IDENTITY)
}

fn render_plan_with(
    plan: &RenderPlan,
    scene: &DecodedScene,
    options: &RenderOptions,
    width: u16,
    height: u16,
    origin_shift: Affine,
) -> Pixmap {
    let rect = plan.rect;
    let mut ctx = RenderContext::new_with(width.max(1), height.max(1), vello_cpu::RenderSettings {
        num_threads: 0,
        ..Default::default()
    });
    ctx.set_transform(origin_shift * device_transform(rect, options.scale));
    if options.white_background {
        ctx.set_paint(Color::from_rgba8(255, 255, 255, 255));
        let mut background = BezPath::new();
        background.move_to((rect.min_x, rect.min_y));
        background.line_to((rect.max_x, rect.min_y));
        background.line_to((rect.max_x, rect.max_y));
        background.line_to((rect.min_x, rect.max_y));
        background.close_path();
        ctx.fill_path(&background);
    }

    let mut resources = Resources::new();
    for item in &plan.items {
        match item.kind {
            RunKind::Text => {
                if let Some(text) = &scene.text {
                    draw_text(&mut ctx, text, item.first, item.count);
                }
            }
            RunKind::Fill => {
                if let Some(fills) = &scene.fills {
                    draw_fills(&mut ctx, fills, item.first, item.count);
                }
            }
            // Strokes and rasters are added once their section decoders land.
            RunKind::Stroke => {
                if let Some(strokes) = &scene.strokes {
                    draw_strokes(&mut ctx, strokes, item.first, item.count);
                }
            }
            RunKind::Raster => {
                if let Some(layers) = &scene.raster_layers {
                    draw_rasters(&mut ctx, layers, &scene.rasters, item.first, item.count);
                }
            }
            RunKind::GradientFill | RunKind::GradientStroke => {}
        }
    }
    ctx.flush();
    let mut pixmap = Pixmap::new(width.max(1), height.max(1));
    ctx.render(pixmap.as_mut(), &mut resources);
    pixmap
}

/// Draw `count` filled paths starting at `first`.
/// Premultiply straight RGBA8 pixels in place, which is what `Pixmap` stores.
fn premultiply(rgba: &mut [u8]) {
    for pixel in rgba.chunks_exact_mut(4) {
        let alpha = u32::from(pixel[3]);
        for channel in &mut pixel[..3] {
            *channel = ((u32::from(*channel) * alpha + 127) / 255) as u8;
        }
    }
}

/// Draw `count` stroked segments starting at `first`.
fn draw_strokes(
    ctx: &mut RenderContext,
    strokes: &kitab_hep::scene::Strokes,
    first: u32,
    count: u32,
) {
    for segment in strokes.run(first, count) {
        let mut path = BezPath::new();
        path.move_to((f64::from(segment.start[0]), f64::from(segment.start[1])));
        let end = (f64::from(segment.end[0]), f64::from(segment.end[1]));
        if segment.is_quad {
            path.quad_to(
                (f64::from(segment.ctrl[0]), f64::from(segment.ctrl[1])),
                end,
            );
        } else {
            path.line_to(end);
        }
        // Caps and joins are not stored; the producer bakes dashes, so a round cap is the
        // closest match to the analytic renderer's segment coverage.
        let width = f64::from((2.0 * segment.half_width).max(0.05));
        ctx.set_stroke(Stroke::new(width));
        let [r, g, b] = segment.color;
        ctx.set_paint(Color::from_rgba8(
            (r.clamp(0.0, 1.0) * 255.0).round() as u8,
            (g.clamp(0.0, 1.0) * 255.0).round() as u8,
            (b.clamp(0.0, 1.0) * 255.0).round() as u8,
            (segment.alpha.clamp(0.0, 1.0) * 255.0).round() as u8,
        ));
        ctx.stroke_path(&path);
    }
}

/// Draw `count` raster layers starting at `first`.
fn draw_rasters(
    ctx: &mut RenderContext,
    layers: &kitab_hep::scene::raster_layers::RasterLayers,
    images: &[Option<kitab_hep::scene::raster_pixels::RasterImage>],
    first: u32,
    count: u32,
) {
    let end = (first + count).min(layers.layers.len() as u32);
    for index in first..end {
        let Some(layer) = layers.layers.get(index as usize) else {
            continue;
        };
        let Some(image) = images.get(index as usize).and_then(|image| image.as_ref()) else {
            continue;
        };
        let (width, height) = (image.width.max(1), image.height.max(1));
        let mut pixmap = Pixmap::new(width as u16, height as u16);
        pixmap.data_as_u8_slice_mut().copy_from_slice(&image.rgba);
        premultiply(pixmap.data_as_u8_slice_mut());

        let mut brush = vello_cpu::peniko::ImageBrush {
            image: vello_cpu::ImageSource::Pixmap(std::sync::Arc::new(pixmap)),
            sampler: vello_cpu::peniko::ImageSampler::default()
                .with_extend(vello_cpu::peniko::Extend::Pad)
                .with_quality(vello_cpu::peniko::ImageQuality::Medium),
        };
        if let Some(alpha) = layer.opacity {
            brush = brush.with_alpha(alpha as f32);
        }

        // The layer matrix maps the unit square (image space normalised to 0..1) to page
        // space, so the paint transform maps image pixels through 1/width, 1/height.
        let m = layer.matrix;
        let paint_transform = Affine::new([
            f64::from(m[0]) / f64::from(width),
            f64::from(m[1]) / f64::from(width),
            f64::from(m[2]) / f64::from(height),
            f64::from(m[3]) / f64::from(height),
            f64::from(m[4]),
            f64::from(m[5]),
        ]);
        // vello encodes the paint at set_paint time, so the transform must be in place.
        ctx.set_paint_transform(paint_transform);
        ctx.set_paint(brush);

        let mut quad = BezPath::new();
        for (corner, (x, y)) in [(0.0, 0.0), (1.0, 0.0), (1.0, 1.0), (0.0, 1.0)]
            .iter()
            .enumerate()
        {
            let px = f64::from(m[0]) * x + f64::from(m[2]) * y + f64::from(m[4]);
            let py = f64::from(m[1]) * x + f64::from(m[3]) * y + f64::from(m[5]);
            if corner == 0 {
                quad.move_to((px, py));
            } else {
                quad.line_to((px, py));
            }
        }
        quad.close_path();
        ctx.fill_path(&quad);
        ctx.reset_paint_transform();
    }
}

/// Draw `count` filled paths starting at `first`.
/// Draw count filled paths starting at irst.
fn draw_fills(ctx: &mut RenderContext, fills: &kitab_hep::scene::Fills, first: u32, count: u32) {
    let end = (first + count).min(fills.paths.len() as u32);
    for index in first..end {
        let Some(path) = fills.paths.get(index as usize) else {
            continue;
        };
        let segments = fills.path_segments(path);
        if segments.is_empty() {
            continue;
        }
        let mut bezier = BezPath::new();
        let mut started = false;
        for segment in segments {
            let (x0, y0) = (f64::from(segment.a[0]), f64::from(segment.a[1]));
            if !started {
                bezier.move_to((x0, y0));
                started = true;
            }
            let end_point = (f64::from(segment.b[0]), f64::from(segment.b[1]));
            if segment.b[2] >= 0.5 {
                let control = (f64::from(segment.a[2]), f64::from(segment.a[3]));
                bezier.quad_to(control, end_point);
            } else {
                bezier.line_to(end_point);
            }
        }
        ctx.set_fill_rule(match path.fill_rule {
            kitab_hep::scene::clip::FillRule::NonZero => Fill::NonZero,
            kitab_hep::scene::clip::FillRule::EvenOdd => Fill::EvenOdd,
        });
        let [r, g, b, a] = path.color;
        ctx.set_paint(Color::from_rgba8(
            (r.clamp(0.0, 1.0) * 255.0).round() as u8,
            (g.clamp(0.0, 1.0) * 255.0).round() as u8,
            (b.clamp(0.0, 1.0) * 255.0).round() as u8,
            (a.clamp(0.0, 1.0) * 255.0).round() as u8,
        ));
        ctx.fill_path(&bezier);
    }
}

fn draw_text(ctx: &mut RenderContext, text: &Text, first: u32, count: u32) {
    let end = (first + count).min(text.instances.count as u32);
    for instance in first..end {
        let mut path = BezPath::new();
        append_glyph_path(text, instance, &mut path);
        if path.elements().is_empty() {
            continue;
        }
        let color = text
            .colors
            .get(instance as usize)
            .copied()
            .unwrap_or([0, 0, 0, 255]);
        ctx.set_paint(Color::from_rgba8(color[0], color[1], color[2], color[3]));
        ctx.fill_path(&path);
    }
}

/// Append the page-space outline of `instance` to `path`.
pub fn append_glyph_path(text: &Text, instance: u32, path: &mut BezPath) {
    let Some(&glyph) = text.instances.glyph.get(instance as usize) else {
        return;
    };
    let Some(meta) = text.glyphs.get(glyph as usize) else {
        return;
    };
    let start = meta.segment_start as usize;
    let end = start + meta.segment_count as usize;
    let Some(segments) = text.segments.segments.get(start..end) else {
        return;
    };
    let matrix = text
        .instances
        .matrix
        .get(instance as usize)
        .copied()
        .unwrap_or([1.0, 0.0, 0.0, 1.0]);
    let origin = text
        .instances
        .origin
        .get(instance as usize)
        .copied()
        .unwrap_or([0.0, 0.0]);
    let map = |x: f32, y: f32| {
        (
            f64::from(matrix[0] * x + matrix[2] * y + origin[0]),
            f64::from(matrix[1] * x + matrix[3] * y + origin[1]),
        )
    };
    let mut started = false;
    for segment in segments {
        let start_point = map(segment.a[0], segment.a[1]);
        if !started {
            path.move_to(start_point);
            started = true;
        }
        let end_point = map(segment.b[0], segment.b[1]);
        if segment.is_quadratic() {
            let control = map(segment.a[2], segment.a[3]);
            path.quad_to(control, end_point);
        } else {
            path.line_to(end_point);
        }
    }
}

/// Encode a pixmap as PNG.
pub fn to_png(pixmap: Pixmap) -> Result<Vec<u8>, String> {
    pixmap.into_png().map_err(|error| error.to_string())
}
