//! Save the exact GPU page pixels before GPUI samples them, for display regressions.
//! Usage: raster_reference <pdf> <page-1-based> <scale> <output.png> [gamma] [gain]
use anyhow::{Context, Result};
use kitab_core::MaskTint;
use kitab_pdf_scene::{device::compile_page, hayro_syntax::Pdf};

fn main() -> Result<()> {
    let mut args = std::env::args().skip(1);
    let path = args.next().context("PDF path required")?;
    let page: usize = args.next().context("page required")?.parse()?;
    let scale: f64 = args.next().context("scale required")?.parse()?;
    let output = args.next().context("output required")?;
    let gamma: f32 = args.next().map(|v| v.parse()).transpose()?.unwrap_or(1.0);
    let gain: f32 = args.next().map(|v| v.parse()).transpose()?.unwrap_or(1.0);
    kitab_core::text_contrast::set_text_contrast(gamma, gain);
    let pdf = Pdf::new(std::fs::read(&path)?).map_err(|e| anyhow::anyhow!("{e:?}"))?;
    let (scene, skipped) = compile_page(&pdf, page.checked_sub(1).context("page must be >= 1")?)
        .map_err(|e| anyhow::anyhow!("{e:?}"))?;
    let mut renderer = kitab_render_gpu::GpuRenderer::new()?;
    let (image, pixels) = if let Some(ink) = scene.monochrome_ink() {
        let tint = MaskTint {
            ink: [ink; 3],
            paper: [1.0; 3],
        };
        let image = renderer.render_page_masked(&scene, scale, tint)?;
        let coverage = renderer.read_mask(&image)?;
        let pixels: Vec<u8> = coverage
            .into_iter()
            .flat_map(|v| {
                let value = ((1.0 - f32::from(v) / 255.0 * (1.0 - ink)) * 255.0).round() as u8;
                [value, value, value, 255]
            })
            .collect();
        (image, pixels)
    } else {
        let image = renderer.render_page(&scene, scale)?;
        let pixels = renderer.read_pixels(&image)?;
        (image, pixels)
    };
    image::save_buffer(
        &output,
        &pixels,
        image.width,
        image.height,
        image::ColorType::Rgba8,
    )?;
    println!(
        "page={page} scale={scale} raster={}x{} skipped={skipped} gamma={gamma} gain={gain} output={output}",
        image.width, image.height
    );
    Ok(())
}
