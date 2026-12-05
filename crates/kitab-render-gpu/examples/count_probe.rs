//! Where does vello stop drawing? Renders prefixes of one page on the GPU and
//! on the CPU and reports how many pixels differ, so the count at which the GPU
//! silently returns a blank page can be bracketed.
//!
//! `count_probe <file.pdf> <page-1-based> [scale]`
//!
//! Set `KITAB_GPU_MAX_ITEMS` / `KITAB_GPU_MAX_CLIPS` high enough that the gate
//! does not refuse the sizes being probed.

use kitab_pdf_scene::{device::compile_page, hayro_syntax::Pdf};
use kitab_render_cpu::native::{SceneOptions, render_scene};
use kitab_render_gpu::{GpuRenderer, scene::to_vello_with};
use vello::kurbo::Affine;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut arguments = std::env::args().skip(1);
    let path = arguments
        .next()
        .ok_or("usage: count_probe <file.pdf> <page>")?;
    let page: usize = arguments.next().ok_or("page?")?.parse()?;
    let scale: f64 = arguments.next().map_or(Ok(1.0), |value| value.parse())?;

    let bytes = std::fs::read(&path)?;
    let pdf = Pdf::new(bytes).map_err(|error| anyhow::anyhow!("{error:?}"))?;
    let (scene, _skipped) =
        compile_page(&pdf, page - 1).map_err(|error| anyhow::anyhow!("{error:?}"))?;
    let width = ((f64::from(scene.width) * scale).round().max(1.0)) as u32;
    let height = ((f64::from(scene.height) * scale).round().max(1.0)) as u32;
    let mut pushes = 0i64;
    let mut pops = 0i64;
    let mut depth = 0i64;
    let mut min_depth = 0i64;
    for item in &scene.items {
        match item {
            kitab_pdf_scene::Item::PushClip { .. } => {
                pushes += 1;
                depth += 1;
            }
            kitab_pdf_scene::Item::PopClip => {
                pops += 1;
                depth -= 1;
                min_depth = min_depth.min(depth);
            }
            _ => {}
        }
    }
    println!(
        "page {}: {} items at {width}x{height} | clip pushes {pushes} pops {pops} final depth {depth} min {min_depth}",
        page - 1,
        scene.items.len()
    );

    // Targets: close whatever layers are still open at the cut, so a prefix is
    // a valid scene (page 9 wraps almost everything in one outer clip).
    // `KITAB_PROBE_CUTS=32000,32768,40000` overrides the default ladder.
    let targets: Vec<usize> = match std::env::var("KITAB_PROBE_CUTS") {
        Ok(value) => value
            .split(',')
            .filter_map(|part| part.trim().parse().ok())
            .collect(),
        Err(_) => vec![2_000, 10_000, 30_000, 60_000, 100_000, 150_000, 200_000],
    };
    let mut cuts: Vec<usize> = targets
        .into_iter()
        .filter(|wanted| *wanted <= scene.items.len())
        .collect();
    cuts.push(scene.items.len());
    cuts.sort_unstable();
    cuts.dedup();

    let mut renderer = GpuRenderer::new()?;
    println!("gpu {}", renderer.adapter().name);
    for cut in cuts {
        let mut prefix = scene.clone();
        prefix.items.truncate(cut);
        let mut open = 0i32;
        for item in &prefix.items {
            match item {
                kitab_pdf_scene::Item::PushClip { .. } => open += 1,
                kitab_pdf_scene::Item::PopClip => open -= 1,
                _ => {}
            }
        }
        for _ in 0..open.max(0) {
            prefix.items.push(kitab_pdf_scene::Item::PopClip);
        }
        let Ok(vello_scene) = to_vello_with(&prefix, Affine::scale(scale)) else {
            println!("{cut:>7} items: refused by the gate");
            continue;
        };
        let gpu = match renderer.render_scene_pixels(&vello_scene, width, height) {
            Ok(pixels) => pixels.2,
            Err(error) => {
                println!("{cut:>7} items: gpu error {error:#}");
                continue;
            }
        };
        let cpu = render_scene(
            &prefix,
            &SceneOptions {
                scale,
                white_background: true,
            },
        )
        .data_as_u8_slice()
        .to_vec();
        let mut dark_gpu = 0u64;
        let mut dark_cpu = 0u64;
        let mut differ = 0u64;
        for (index, pixel) in gpu.chunks_exact(4).enumerate() {
            let gpu_luma = u32::from(pixel[0]) + u32::from(pixel[1]) + u32::from(pixel[2]);
            let cpu_pixel = &cpu[index * 4..index * 4 + 4];
            let cpu_luma =
                u32::from(cpu_pixel[0]) + u32::from(cpu_pixel[1]) + u32::from(cpu_pixel[2]);
            if gpu_luma < 600 {
                dark_gpu += 1;
            }
            if cpu_luma < 600 {
                dark_cpu += 1;
            }
            if gpu_luma.abs_diff(cpu_luma) > 96 {
                differ += 1;
            }
        }
        let total = u64::from(width) * u64::from(height);
        let clips: usize = prefix
            .items
            .iter()
            .filter(|item| matches!(item, kitab_pdf_scene::Item::PushClip { .. }))
            .count();
        println!(
            "{cut:>7} items / {clips:>6} clips: dark gpu {dark_gpu:>8} cpu {dark_cpu:>8} | differ {:>6.2}% of page",
            100.0 * differ as f64 / total as f64
        );
    }
    Ok(())
}
