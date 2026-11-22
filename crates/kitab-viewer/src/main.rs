//! Continuous-scroll GPUI viewer with a tiled raster cache.
//!
//! This is the P1.5 shape of the kitab-pdf render path: pages are stacked vertically in a
//! single scroll container, painted from cached tiles, and only tiles that are visible get
//! rasterized. It shares `kitab-render-cpu` with the `.hep` path, so switching the source
//! only changes where the scene comes from.
//!
//! ```text
//! kitab-viewer <file.hep|file.pdf> [--scale S]
//! keys: j/k or PageUp/PageDown scroll, +/- zoom, g/G first/last page
//! ```

use gpui::{
    App, Application, Bounds, Context, IntoElement, Render, Window, WindowBounds, WindowOptions,
    div, img, prelude::*, px, size,
};
use kitab_hep::container::HepFile;
use kitab_hep::scene::DecodedScene;
use kitab_pdf_scene::hayro_syntax::Pdf;
use kitab_render_cpu::native::{SceneOptions, render_scene_region};
use kitab_render_cpu::{RenderOptions, render_page};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// Device pixels per tile edge; 512 keeps a tile at ~1 MiB of RGBA.
const TILE: u32 = 512;
/// Upper bound on cached tile bytes; beyond this the oldest tiles are dropped.
const TILE_BUDGET: usize = 384 * 1024 * 1024;

fn main() {
    let mut path = None;
    let mut scale = 1.0f64;
    let mut start_page = 0usize;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--scale" => {
                scale = args
                    .next()
                    .and_then(|value| value.parse().ok())
                    .unwrap_or(1.0)
            }
            "--page" => {
                start_page = args
                    .next()
                    .and_then(|value| value.parse().ok())
                    .unwrap_or(0)
            }
            other if !other.starts_with("--") => path = Some(PathBuf::from(other)),
            other => eprintln!("ignoring unknown flag {other}"),
        }
    }
    let Some(path) = path else {
        eprintln!("usage: kitab-viewer <file.hep|file.pdf> [--scale S]");
        std::process::exit(2);
    };
    let viewer = Viewer::load(&path, scale, start_page).unwrap_or_else(|error| {
        eprintln!("{error}");
        std::process::exit(1);
    });

    Application::new().run(move |cx: &mut App| {
        let bounds = Bounds {
            origin: gpui::point(px(60.0), px(60.0)),
            size: size(px(1000.0), px(1150.0)),
        };
        let handle = cx.open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                titlebar: None,
                ..Default::default()
            },
            move |_window, cx| cx.new(|cx| Viewer::new(viewer, cx)),
        );
        if let Err(error) = handle {
            eprintln!("could not open the window: {error}");
            std::process::exit(1);
        }
        cx.activate(true);
    });
}

/// Where pages come from.
enum Source {
    /// A pre-baked HEP archive.
    Hep(DecodedScene),
    /// A PDF compiled through hayro.
    Pdf(Pdf),
}

struct PageMetric {
    width: f32,
    height: f32,
}

/// Cache key of one tile: page, scale in thousandths, tile column and row.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct TileKey {
    page: u32,
    scale: u32,
    column: u32,
    row: u32,
}

/// Tiles plus a byte-bounded eviction order.
#[derive(Default)]
struct TileCache {
    tiles: HashMap<TileKey, Arc<gpui::RenderImage>>,
    order: Vec<TileKey>,
    bytes: usize,
}

impl TileCache {
    fn insert(&mut self, key: TileKey, image: Arc<gpui::RenderImage>, bytes: usize) {
        if self.tiles.insert(key, image).is_none() {
            self.order.push(key);
            self.bytes += bytes;
        }
        while self.bytes > TILE_BUDGET && !self.order.is_empty() {
            let oldest = self.order.remove(0);
            if let Some(image) = self.tiles.remove(&oldest) {
                self.bytes = self.bytes.saturating_sub(image_bytes(&image));
            }
        }
    }

    fn clear(&mut self) {
        self.tiles.clear();
        self.order.clear();
        self.bytes = 0;
    }
}

fn image_bytes(image: &gpui::RenderImage) -> usize {
    let size = image.size(0);
    (size.width.0.max(0) as usize) * (size.height.0.max(0) as usize) * 4
}

struct Viewer {
    source: Source,
    metrics: Vec<PageMetric>,
    scale: f64,
    scroll: gpui::ScrollHandle,
    cache: TileCache,
    /// Pages whose tiles are already queued this frame, to avoid re-walking the cache.
    last_visible: (usize, usize),
    /// A one-shot scroll target applied on the first frame.
    pending_scroll: Option<usize>,
}

impl Viewer {
    fn load(path: &Path, scale: f64, start_page: usize) -> Result<Self, String> {
        // Both backends keep their bytes alive for the document's lifetime; this process is
        // a viewer, so leaking one buffer keeps every lifetime trivial.
        let bytes: &'static [u8] = Box::leak(
            std::fs::read(path)
                .map_err(|error| format!("{}: {error}", path.display()))?
                .into_boxed_slice(),
        );
        let (source, metrics) = match path.extension().and_then(|ext| ext.to_str()) {
            Some("hep") => {
                let file = HepFile::parse(bytes)
                    .map_err(|error| format!("{}: {error}", path.display()))?;
                let scene = DecodedScene::load(&file)
                    .map_err(|error| format!("{}: {error}", path.display()))?;
                let metrics = page_metrics_hep(&scene);
                (Source::Hep(scene), metrics)
            }
            Some("pdf") => {
                let pdf = Pdf::new(bytes.to_vec())
                    .map_err(|error| format!("{}: {error:?}", path.display()))?;
                let metrics = page_metrics_pdf(&pdf);
                (Source::Pdf(pdf), metrics)
            }
            other => {
                return Err(format!(
                    "{}: unsupported extension {other:?} (want .hep or .pdf)",
                    path.display()
                ));
            }
        };
        Ok(Self {
            source,
            metrics,
            scale,
            scroll: gpui::ScrollHandle::new(),
            cache: TileCache::default(),
            last_visible: (usize::MAX, usize::MAX),
            pending_scroll: Some(start_page),
        })
    }

    fn new(viewer: Self, _cx: &mut Context<Self>) -> Self {
        viewer
    }

    fn page_count(&self) -> usize {
        self.metrics.len()
    }

    /// Rasterize every tile of `page` that is not cached, and return the page's tiles in
    /// paint order.
    fn tiles_of(&mut self, page: usize) -> Vec<(u32, u32, u32, u32, Arc<gpui::RenderImage>)> {
        let metric = &self.metrics[page];
        let width = (f64::from(metric.width) * self.scale).round().max(1.0) as u32;
        let height = (f64::from(metric.height) * self.scale).round().max(1.0) as u32;
        let columns = width.div_ceil(TILE);
        let rows = height.div_ceil(TILE);
        let scale_key = (self.scale * 1000.0).round() as u32;

        let mut out = Vec::with_capacity((columns * rows) as usize);
        for row in 0..rows {
            for column in 0..columns {
                let key = TileKey {
                    page: page as u32,
                    scale: scale_key,
                    column,
                    row,
                };
                let tile_width = TILE.min(width - column * TILE);
                let tile_height = TILE.min(height - row * TILE);
                if let Some(image) = self.cache.tiles.get(&key) {
                    out.push((row, column, tile_width, tile_height, image.clone()));
                    continue;
                }
                let Some(image) = self.rasterize_tile(page, key) else {
                    continue;
                };
                self.cache.insert(key, image.clone(), image_bytes(&image));
                out.push((row, column, tile_width, tile_height, image));
            }
        }
        out
    }

    fn rasterize_tile(&self, page: usize, key: TileKey) -> Option<Arc<gpui::RenderImage>> {
        let metric = &self.metrics[page];
        let x0 = f64::from(key.column * TILE) / self.scale;
        let y0 = f64::from(key.row * TILE) / self.scale;
        let x1 = (f64::from((key.column + 1) * TILE) / self.scale).min(f64::from(metric.width));
        let y1 = (f64::from((key.row + 1) * TILE) / self.scale).min(f64::from(metric.height));
        if x1 <= x0 || y1 <= y0 {
            return None;
        }
        let pixmap = match &self.source {
            Source::Pdf(pdf) => {
                let (scene, _skipped) = kitab_pdf_scene::device::compile_page(pdf, page).ok()?;
                render_scene_region(
                    &scene,
                    &SceneOptions {
                        scale: self.scale,
                        white_background: true,
                    },
                    (x0, y0, x1, y1),
                )
            }
            Source::Hep(scene) => {
                // Archives store whole pages; render the page once at this scale.
                render_page(
                    scene,
                    page as u32,
                    &RenderOptions {
                        scale: self.scale,
                        white_background: true,
                    },
                )
                .ok()?
            }
        };
        Some(pixmap_to_render_image(pixmap))
    }

    fn zoom(&mut self, factor: f64) {
        let next = (self.scale * factor).clamp(0.25, 4.0);
        if (next - self.scale).abs() < 1e-6 {
            return;
        }
        self.scale = next;
        // Tiles are keyed by scale, so stale ones are simply never looked up again.
        self.cache.clear();
        self.last_visible = (usize::MAX, usize::MAX);
    }
}

fn page_metrics_hep(scene: &DecodedScene) -> Vec<PageMetric> {
    (0..scene.manifest.scene.page_count)
        .map(|page| match kitab_render_cpu::page_rect(scene, page) {
            Some(rect) => PageMetric {
                width: rect.width() as f32,
                height: rect.height() as f32,
            },
            None => PageMetric {
                width: 595.0,
                height: 842.0,
            },
        })
        .collect()
}

fn page_metrics_pdf(pdf: &Pdf) -> Vec<PageMetric> {
    pdf.pages()
        .iter()
        .map(|page| {
            let (width, height) = page.render_dimensions();
            PageMetric { width, height }
        })
        .collect()
}

/// Convert a vello_cpu pixmap (premultiplied RGBA8) into a GPUI `RenderImage` (BGRA8).
fn pixmap_to_render_image(pixmap: vello_cpu::Pixmap) -> Arc<gpui::RenderImage> {
    let (width, height) = (u32::from(pixmap.width()), u32::from(pixmap.height()));
    let mut bytes = pixmap.data_as_u8_slice().to_vec();
    // `Pixmap` stores premultiplied RGBA; GPUI wants straight-alpha BGRA, so unpremultiply
    // and swap the red and blue channels in one pass.
    for pixel in bytes.chunks_exact_mut(4) {
        let alpha = u32::from(pixel[3]);
        if alpha > 0 && alpha < 255 {
            for channel in &mut pixel[..3] {
                *channel = ((u32::from(*channel) * 255 + alpha / 2) / alpha).min(255) as u8;
            }
        }
        pixel.swap(0, 2);
    }
    let buffer =
        image::RgbaImage::from_raw(width, height, bytes).expect("pixmap size matches its buffer");
    Arc::new(gpui::RenderImage::new([image::Frame::new(buffer)]))
}

impl Render for Viewer {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // Only the pages the scroll handle reports as visible get tiles. `top_item` /
        // `bottom_item` are tracked during prepaint, so the very first frame falls back to
        // page zero.
        let page_count = self.page_count();
        if let Some(page) = self.pending_scroll.take() {
            if page > 0 && page < page_count {
                self.scroll.scroll_to_item(page);
            }
        }
        let top = self.scroll.top_item().min(page_count.saturating_sub(1));
        let bottom = self.scroll.bottom_item().min(page_count.saturating_sub(1));
        let (first, last) = (
            top.saturating_sub(1),
            (bottom + 1).min(page_count.saturating_sub(1)),
        );

        let mut pages: Vec<gpui::AnyElement> = Vec::with_capacity(last + 1 - first.min(last));
        let mut rendered = Vec::new();
        for page in first..=last.max(first) {
            let tiles = self.tiles_of(page);
            rendered.push((page, tiles));
        }
        let metric_width = self
            .metrics
            .get(first)
            .map(|metric| f64::from(metric.width) * self.scale)
            .unwrap_or(595.0);

        for page in 0..page_count {
            let metric = &self.metrics[page];
            let width = f64::from(metric.width) * self.scale;
            let height = f64::from(metric.height) * self.scale;
            let mut page_div = div()
                .w(px(width as f32))
                .h(px(height as f32))
                .flex()
                .flex_col()
                .bg(gpui::white());
            if let Some((_, tiles)) = rendered.iter().find(|(index, _)| *index == page) {
                let mut rows = (height as u32).div_ceil(TILE);
                if rows == 0 {
                    rows = 1;
                }
                for row in 0..rows {
                    let mut row_div = div().flex().flex_row();
                    for (_, _, tile_width, tile_height, image) in
                        tiles.iter().filter(|(r, _, _, _, _)| *r == row)
                    {
                        row_div = row_div.child(
                            div()
                                .w(px(*tile_width as f32))
                                .h(px(*tile_height as f32))
                                .child(img(gpui::ImageSource::Render(image.clone())).size_full()),
                        );
                    }
                    page_div = page_div.child(row_div);
                }
            }
            pages.push(page_div.into_any_element());
        }
        let _ = metric_width;

        div()
            .size_full()
            .bg(gpui::rgb(0x303030))
            .flex()
            .flex_col()
            .items_center()
            .id("pages")
            .overflow_y_scroll()
            .track_scroll(&self.scroll)
            .on_key_down(cx.listener(
                move |this: &mut Viewer, event: &gpui::KeyDownEvent, _window, cx| {
                    match event.keystroke.key.as_str() {
                        "j" | "pagedown" | "space" => {
                            let page = (this.scroll.top_item() + 1)
                                .min(this.page_count().saturating_sub(1));
                            this.scroll.scroll_to_item(page);
                            cx.notify();
                        }
                        "k" | "pageup" => {
                            let page = this.scroll.top_item().saturating_sub(1);
                            this.scroll.scroll_to_item(page);
                            cx.notify();
                        }
                        "g" => {
                            this.scroll.scroll_to_item(0);
                            cx.notify();
                        }
                        "G" => {
                            this.scroll
                                .scroll_to_item(this.page_count().saturating_sub(1));
                            cx.notify();
                        }
                        "=" | "+" => {
                            this.zoom(1.25);
                            cx.notify();
                        }
                        "-" => {
                            this.zoom(0.8);
                            cx.notify();
                        }
                        _ => {}
                    }
                },
            ))
            .children(pages)
    }
}
