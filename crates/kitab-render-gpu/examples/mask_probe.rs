//! How far is vello's luminance-mask layer from a PDF soft mask?
//!
//! ```text
//! cargo run --release -p kitab-render-gpu --example mask_probe -- <fixture.pdf> [--scale S]
//! ```
//!
//! The engine refuses soft-mask pages (`Unsupported::SoftMask`) and draws them
//! on the CPU, because vello's `push_luminance_mask_layer` multiplies what is
//! already in the layer (`rgba = bg * luminance` in `fine.wgsl`) while a PDF
//! soft mask multiplies the group drawn *after* the `PushMask`. This probe turns
//! that reading of the source into numbers: it renders the page both ways and
//! prints the difference from the CPU renderer, which is exact.
//!
//! Expect a large `over32` — that is the point. The file exists so nobody has to
//! re-derive "can we just use the mask layer?" from the shaders again (D21).

use std::path::PathBuf;

use kitab_pdf_scene::device::compile_page;
use kitab_pdf_scene::hayro_syntax::Pdf;
use kitab_render_cpu::native::{SceneOptions, render_scene};
use kitab_render_gpu::{GpuRenderer, scene};
use vello::kurbo::Affine;

struct Metrics {
    mean_abs: f64,
    over2: f64,
    over32: f64,
    max: u8,
}

fn metrics(reference: &[u8], ours: &[u8], pixels: usize) -> Metrics {
    let mut total = 0u64;
    let mut over2 = 0usize;
    let mut over32 = 0usize;
    let mut max = 0u8;
    for i in 0..pixels {
        let mut worst = 0u8;
        for channel in 0..4 {
            // The CPU renderer answers BGRA, the GPU texture RGBA.
            let channel_index = match channel {
                0 => 2,
                1 => 1,
                2 => 0,
                other => other,
            };
            let a = reference[i * 4 + channel_index];
            let b = ours[i * 4 + channel];
            let difference = a.abs_diff(b);
            total += u64::from(difference);
            worst = worst.max(difference);
        }
        if worst > 2 {
            over2 += 1;
        }
        if worst > 32 {
            over32 += 1;
        }
        max = max.max(worst);
    }
    let pixels = pixels.max(1);
    Metrics {
        mean_abs: total as f64 / (pixels * 4) as f64,
        over2: over2 as f64 * 100.0 / pixels as f64,
        over32: over32 as f64 * 100.0 / pixels as f64,
        max,
    }
}

fn main() -> anyhow::Result<()> {
    let mut scale = 1.0f64;
    let mut fixture: Option<PathBuf> = None;
    let mut arguments = std::env::args().skip(1);
    while let Some(argument) = arguments.next() {
        match argument.as_str() {
            "--scale" => scale = arguments.next().unwrap_or_default().parse()?,
            other => fixture = Some(PathBuf::from(other)),
        }
    }
    let Some(fixture) = fixture else {
        anyhow::bail!("usage: mask_probe [--scale S] <fixture.pdf>");
    };

    let bytes = std::fs::read(&fixture)?;
    let pdf = Pdf::new(bytes).map_err(|error| anyhow::anyhow!("{error:?}"))?;
    let (scene, skipped) = compile_page(&pdf, 0).map_err(|error| anyhow::anyhow!("{error:?}"))?;
    let masks = scene
        .items
        .iter()
        .filter(|item| matches!(item, kitab_pdf_scene::Item::PushMask(_)))
        .count();
    println!(
        "{}: {} items, {skipped} skipped, {masks} soft mask(s)",
        fixture.display(),
        scene.items.len()
    );
    if masks == 0 {
        println!("no soft mask on page 0: nothing to probe");
        return Ok(());
    }

    if std::env::var_os("MASK_PROBE_ITEMS").is_some() {
        for (index, item) in scene.items.iter().enumerate() {
            let kind = match item {
                kitab_pdf_scene::Item::Fill { .. } => "fill",
                kitab_pdf_scene::Item::Stroke { .. } => "stroke",
                kitab_pdf_scene::Item::Glyph { .. } => "glyph",
                kitab_pdf_scene::Item::Image { .. } => "image",
                kitab_pdf_scene::Item::PushClip { .. } => "push-clip",
                kitab_pdf_scene::Item::PopClip => "pop-clip",
                kitab_pdf_scene::Item::PushGroup { .. } => "push-group",
                kitab_pdf_scene::Item::PopGroup => "pop-group",
                kitab_pdf_scene::Item::PushMask(mask) => {
                    println!(
                        "  {index:>2} push-mask({} items, {:?})",
                        mask.items.len(),
                        mask.kind
                    );
                    continue;
                }
                kitab_pdf_scene::Item::PopMask => "pop-mask",
            };
            println!("  {index:>2} {kind}");
        }
    }
    // What the engine does: refuse, so the page goes to the CPU.
    match scene::to_vello(&scene, scale) {
        Ok(_) => println!("engine mapping: accepted (unexpected for a mask page)"),
        Err(error) => println!("engine mapping: refused ({error})"),
    }

    let width = ((f64::from(scene.width) * scale).round().max(1.0)) as u32;
    let height = ((f64::from(scene.height) * scale).round().max(1.0)) as u32;
    let cpu = render_scene(
        &scene,
        &SceneOptions {
            scale,
            white_background: true,
        },
    );
    let cpu = cpu.data_as_u8_slice().to_vec();
    let pixels = (width * height) as usize;

    let probe = scene::to_vello_with_luminance_masks(&scene, Affine::scale(scale))?;
    let mut renderer = GpuRenderer::new()?;
    let (gpu_width, gpu_height, gpu) = renderer.render_scene_pixels(&probe, width, height)?;
    println!(
        "gpu: {} ({gpu_width}x{gpu_height})",
        renderer.adapter().name
    );
    let result = metrics(&cpu, &gpu, pixels);
    println!(
        "luminance-mask layer vs cpu: mean {:.3}, over2 {:.3}%, over32 {:.3}%, max {}",
        result.mean_abs, result.over2, result.over32, result.max
    );

    // Same comparison for the refused mapping is impossible (no scene), so the
    // CPU numbers above are the reference the engine's fallback reproduces
    // bit for bit (`soft_mask_pages_fall_back_to_bytes`).
    let out = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target/mask-probe");
    std::fs::create_dir_all(&out)?;
    let mut cpu_rgba = cpu.clone();
    for pixel in cpu_rgba.chunks_exact_mut(4) {
        pixel.swap(0, 2);
    }
    image::save_buffer(
        out.join("cpu.png"),
        &cpu_rgba,
        gpu_width,
        gpu_height,
        image::ExtendedColorType::Rgba8,
    )?;
    image::save_buffer(
        out.join("luminance-mask.png"),
        &gpu,
        gpu_width,
        gpu_height,
        image::ExtendedColorType::Rgba8,
    )?;
    println!("wrote {}/{{cpu,luminance-mask}}.png", out.display());
    Ok(())
}
