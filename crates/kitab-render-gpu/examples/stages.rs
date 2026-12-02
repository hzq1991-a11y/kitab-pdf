//! Diagnostic: which step of the GPU path leaves the process crashing at exit?
//!
//! ```text
//! cargo run --release -p kitab-render-gpu --example stages
//! ```
//!
//! Each stage prints when it starts and when its object is dropped, so an access
//! violation at exit can be attributed to the last stage that ran.

use kitab_pdf_scene::{Color, FillRule, Item, PageScene};
use kitab_render_gpu::{GpuRenderer, interop};
use vello::kurbo::{BezPath, Rect, Shape};

fn page() -> PageScene {
    let mut arguments = std::env::args().skip(1);
    let mut width = 64.0f32;
    let mut height = 64.0f32;
    while let Some(argument) = arguments.next() {
        match argument.as_str() {
            "--width" => width = arguments.next().unwrap_or_default().parse().unwrap_or(64.0),
            "--height" => height = arguments.next().unwrap_or_default().parse().unwrap_or(64.0),
            _ => {}
        }
    }
    eprintln!("page {width}x{height}");
    let mut rect = BezPath::new();
    rect.extend(
        Rect::new(4.0, 4.0, f64::from(width) - 4.0, f64::from(height) - 4.0).path_elements(0.1),
    );
    PageScene {
        width,
        height,
        items: vec![Item::Fill {
            path: rect,
            paint: kitab_pdf_scene::Paint::Solid(Color::from_rgba8(200, 40, 30, 255)),
            rule: FillRule::NonZero,
        }],
    }
}

fn main() {
    eprintln!("stage 0: create renderer");
    let mut renderer = GpuRenderer::new().expect("gpu renderer");
    eprintln!("stage 0: ok, {}", renderer.adapter().name);

    eprintln!("stage 1: raw shared texture");
    let shared = interop::create_shared_texture(renderer.device(), 64, 64).expect("shared texture");
    eprintln!("stage 1: handle {:#x}, dropping", shared.handle);
    drop(shared);
    eprintln!("stage 1: dropped");

    eprintln!("stage 2: render a page");
    let image = renderer.render_page(&page(), 1.0).expect("render page");
    eprintln!(
        "stage 2: {}x{} handle {:#x}",
        image.width, image.height, image.handle
    );

    eprintln!("stage 3: read the page back");
    let pixels = renderer.read_pixels(&image).expect("read pixels");
    eprintln!("stage 3: {} bytes", pixels.len());

    eprintln!("stage 4: clear + drop renderer");
    renderer.clear();
    drop(renderer);
    eprintln!("stage 4: done");

    eprintln!("stage 5: cpu render of the same page");
    let cpu = kitab_render_cpu::native::render_scene(
        &page(),
        &kitab_render_cpu::native::SceneOptions {
            scale: 1.0,
            white_background: true,
        },
    );
    eprintln!("stage 5: {}x{}", cpu.width(), cpu.height());

    eprintln!("stage 6: save a png");
    image::save_buffer(
        "target/diff/stages.png",
        cpu.data_as_u8_slice(),
        u32::from(cpu.width()),
        u32::from(cpu.height()),
        image::ExtendedColorType::Rgba8,
    )
    .expect("save png");
    eprintln!("stage 6: done");
}
