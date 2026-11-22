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

pub mod plan;

use kitab_hep::scene::{DecodedScene, RunKind, Text};
use vello_cpu::kurbo::{Affine, BezPath};
use vello_cpu::peniko::Color;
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
    let range = scene.manifest.scene.page_primitive_range(page);
    // Documents with nothing but text carry no draw runs: the page's text window is the
    // drawing order in that case.
    let Some(runs) = &scene.draw_runs else {
        if let Some((first, end)) = scene.manifest.scene.page_text_range(page) {
            plan.push(RunKind::Text, first, end - first, None);
        }
        return Ok(plan);
    };
    for run in &runs.runs {
        let first = run.first;
        let end = first.saturating_add(run.count);
        if let Some(range) = range {
            // Runs are emitted per page, so anything outside the page's primitive window
            // belongs to another page.
            if end <= range.0 || first >= range.1 {
                continue;
            }
        }
        plan.push(run.kind, first, run.count, run.clip);
    }
    Ok(plan)
}

/// Rasterize `page` of `scene`.
pub fn render_page(
    scene: &DecodedScene,
    page: u32,
    options: &RenderOptions,
) -> Result<Pixmap, RenderError> {
    let plan = plan_page(scene, page)?;
    let rect = plan.rect;
    let width = (rect.width() * options.scale).round().max(1.0) as u16;
    let height = (rect.height() * options.scale).round().max(1.0) as u16;

    let mut ctx = RenderContext::new(width.max(1), height.max(1));
    ctx.set_transform(device_transform(rect, options.scale));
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
            // Fills, strokes and rasters are added once their section decoders land.
            RunKind::Fill
            | RunKind::Stroke
            | RunKind::Raster
            | RunKind::GradientFill
            | RunKind::GradientStroke => {}
        }
    }
    ctx.flush();
    let mut pixmap = Pixmap::new(width.max(1), height.max(1));
    ctx.render(pixmap.as_mut(), &mut resources);
    Ok(pixmap)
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
