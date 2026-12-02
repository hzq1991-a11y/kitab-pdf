//! Diagnostic: where does teardown crash after rendering a real page?
//!
//! ```text
//! cargo run --release -p kitab-render-gpu --example teardown_page -- <fixture.pdf>
//! ```

use kitab_pdf_scene::{device::compile_page, hayro_syntax::Pdf};
use kitab_render_gpu::GpuRenderer;

fn main() -> anyhow::Result<()> {
    let fixture = std::env::args().nth(1).expect("fixture path");
    eprintln!("read + parse");
    let pdf = Pdf::new(std::fs::read(&fixture)?).map_err(|error| anyhow::anyhow!("{error:?}"))?;
    eprintln!("compile");
    let (scene, skipped) = compile_page(&pdf, 0).map_err(|error| anyhow::anyhow!("{error:?}"))?;
    eprintln!("{} items, {skipped} skipped", scene.items.len());

    eprintln!("create renderer");
    let mut renderer = GpuRenderer::new()?;
    eprintln!("render");
    let image = renderer.render_page(&scene, 1.0)?;
    eprintln!("rendered {}x{}", image.width, image.height);
    eprintln!("read back");
    let pixels = renderer.read_pixels(&image)?;
    eprintln!("read {} bytes", pixels.len());

    eprintln!("cpu render of the same page, while the gpu device is alive");
    let cpu = kitab_render_cpu::native::render_scene(
        &scene,
        &kitab_render_cpu::native::SceneOptions {
            scale: 1.0,
            white_background: true,
        },
    );
    eprintln!("cpu {}x{}", cpu.width(), cpu.height());
    eprintln!("save the gpu pixels as a png");
    image::save_buffer(
        "target/diff/teardown_page.png",
        &pixels,
        image.width,
        image.height,
        image::ExtendedColorType::Rgba8,
    )?;
    eprintln!("png saved");
    drop(cpu);

    eprintln!("drop pixels");
    drop(pixels);
    eprintln!("drop scene");
    drop(scene);
    eprintln!("drop pdf");
    drop(pdf);
    eprintln!("clear renderer (drops page textures)");
    renderer.clear();
    eprintln!("textures dropped");
    eprintln!("drop renderer");
    drop(renderer);
    eprintln!("renderer dropped; main returns");
    Ok(())
}
