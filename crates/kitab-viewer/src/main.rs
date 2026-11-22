//! Minimal GPUI viewer: one document, one page at a time, rasterized on the CPU.
//!
//! Two sources are supported and they share everything after the render call:
//!
//! * `.hep` — a pre-baked archive decoded by `kitab-hep`;
//! * `.pdf` — compiled on the fly through `hayro` (`kitab-pdf-scene`), which is the P2 path
//!   that removes the HEPR CLI from the loop.
//!
//! ```text
//! kitab-viewer <file.hep|file.pdf> [--page N] [--scale S]
//! ```

use gpui::{
    App, Application, Bounds, Context, IntoElement, Render, Window, WindowBounds, WindowOptions,
    div, img, prelude::*, px, size,
};
use kitab_hep::container::HepFile;
use kitab_hep::scene::DecodedScene;
use kitab_pdf_scene::hayro_syntax::Pdf;
use kitab_render_cpu::native::{SceneOptions, render_scene};
use kitab_render_cpu::{RenderOptions, render_page};
use std::path::{Path, PathBuf};
use std::sync::Arc;

fn main() {
    let mut path = None;
    let mut page = 0u32;
    let mut scale = 1.0f64;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--page" => {
                page = args
                    .next()
                    .and_then(|value| value.parse().ok())
                    .unwrap_or(0)
            }
            "--scale" => {
                scale = args
                    .next()
                    .and_then(|value| value.parse().ok())
                    .unwrap_or(1.0)
            }
            other if !other.starts_with("--") => path = Some(PathBuf::from(other)),
            other => eprintln!("ignoring unknown flag {other}"),
        }
    }
    let Some(path) = path else {
        eprintln!("usage: kitab-viewer <file.hep|file.pdf> [--page N] [--scale S]");
        std::process::exit(2);
    };
    let viewer = Viewer::load(&path, page, scale).unwrap_or_else(|error| {
        eprintln!("{error}");
        std::process::exit(1);
    });

    Application::new().run(move |cx: &mut App| {
        let bounds = Bounds {
            origin: gpui::point(px(60.0), px(60.0)),
            size: size(px(1000.0), px(1200.0)),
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

/// Where the pixels come from.
enum Source {
    /// A pre-baked HEP archive.
    Hep(DecodedScene),
    /// A PDF compiled through hayro.
    Pdf(Pdf),
}

/// The window contents: one rasterized page plus navigation state.
struct Viewer {
    source: Source,
    page: u32,
    scale: f64,
    image: Arc<gpui::RenderImage>,
}

impl Viewer {
    /// Load a document and rasterize the requested page before the window opens.
    fn load(path: &Path, page: u32, scale: f64) -> Result<Self, String> {
        // Both backends keep the file bytes alive for the lifetime of the document, and the
        // process is a viewer, so leaking one buffer is the simplest correct choice.
        let bytes: &'static [u8] = Box::leak(
            std::fs::read(path)
                .map_err(|error| format!("{}: {error}", path.display()))?
                .into_boxed_slice(),
        );
        let source = match path.extension().and_then(|ext| ext.to_str()) {
            Some("hep") => {
                let file = HepFile::parse(bytes)
                    .map_err(|error| format!("{}: {error}", path.display()))?;
                Source::Hep(
                    DecodedScene::load(&file)
                        .map_err(|error| format!("{}: {error}", path.display()))?,
                )
            }
            Some("pdf") => Source::Pdf(
                Pdf::new(bytes.to_vec())
                    .map_err(|error| format!("{}: {error:?}", path.display()))?,
            ),
            other => {
                return Err(format!(
                    "{}: unsupported extension {other:?} (want .hep or .pdf)",
                    path.display()
                ));
            }
        };
        let image = rasterize(&source, page, scale)?;
        Ok(Self {
            source,
            page,
            scale,
            image,
        })
    }

    fn new(viewer: Self, _cx: &mut Context<Self>) -> Self {
        viewer
    }

    fn page_count(&self) -> u32 {
        match &self.source {
            Source::Hep(scene) => scene.manifest.scene.page_count,
            Source::Pdf(pdf) => pdf.pages().len() as u32,
        }
    }

    fn show(&mut self, page: u32) {
        if let Ok(image) = rasterize(&self.source, page, self.scale) {
            self.page = page;
            self.image = image;
        }
    }
}

/// Rasterize one page from either backend.
fn rasterize(source: &Source, page: u32, scale: f64) -> Result<Arc<gpui::RenderImage>, String> {
    let pixmap = match source {
        Source::Hep(scene) => render_page(
            scene,
            page,
            &RenderOptions {
                scale,
                white_background: true,
            },
        ),
        Source::Pdf(pdf) => {
            let (scene, _skipped) = kitab_pdf_scene::device::compile_page(pdf, page as usize)
                .map_err(|error| error.to_string())?;
            Ok(render_scene(
                &scene,
                &SceneOptions {
                    scale,
                    white_background: true,
                },
            ))
        }
    }
    .map_err(|error: kitab_render_cpu::RenderError| error.to_string())?;
    Ok(pixmap_to_render_image(pixmap))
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
        let page_count = self.page_count();
        div()
            .size_full()
            .bg(gpui::white())
            .flex()
            .items_center()
            .justify_center()
            .child(img(gpui::ImageSource::Render(self.image.clone())).max_w_full())
            .on_key_down(cx.listener(
                move |this: &mut Viewer, event: &gpui::KeyDownEvent, _window, cx| {
                    match event.keystroke.key.as_str() {
                        "pagedown" | "right" | "space" if this.page + 1 < page_count => {
                            this.show(this.page + 1);
                            cx.notify();
                        }
                        "pageup" | "left" if this.page > 0 => {
                            this.show(this.page - 1);
                            cx.notify();
                        }
                        _ => {}
                    }
                },
            ))
    }
}
