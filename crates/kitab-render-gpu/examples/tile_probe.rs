//! Can a tile of a page that is too big for the whole-page GPU path be drawn
//! on the GPU, and does it match the CPU?
//!
//! ```text
//! cargo run --release -p kitab-render-gpu --example tile_probe -- <file.pdf> <page> <scale> [x,y ...]
//! ```
//!
//! Prints how many items survive the tile cull (the number that decides whether
//! the encoder copes) and the per-pixel difference between the GPU tile and the
//! CPU tile. ZZZ4 page 9 is the case this exists for: 233k items whole, with a
//! clip around every drawing.

use std::path::PathBuf;

use kitab_pdf_scene::{device::compile_page_at, hayro_syntax::Pdf};
use kitab_render_cpu::native::{SceneOptions, render_scene_region};
use kitab_render_gpu::{GpuRenderer, scene};
use vello::kurbo::Rect;

fn compare(gpu: &[u8], cpu: &[u8]) -> (f64, f64, u8) {
    let mut sum = 0.0f64;
    let mut over2 = 0usize;
    let mut max = 0u8;
    let mut counted = 0usize;
    for i in 0..gpu.len() / 4 {
        let (r, g, b) = (i * 4, i * 4 + 1, i * 4 + 2);
        if b + 2 >= cpu.len() {
            break;
        }
        // Both the GPU readback and native CPU Pixmap contain RGBA rows.
        let diff = (i32::from(gpu[r]) - i32::from(cpu[r]))
            .abs()
            .max((i32::from(gpu[g]) - i32::from(cpu[g])).abs())
            .max((i32::from(gpu[b]) - i32::from(cpu[b])).abs());
        sum += f64::from(diff);
        if diff > 2 {
            over2 += 1;
        }
        max = max.max(diff as u8);
        counted += 1;
    }
    (
        sum / counted.max(1) as f64,
        over2 as f64 / counted.max(1) as f64 * 100.0,
        max,
    )
}

fn main() -> anyhow::Result<()> {
    let mut arguments = std::env::args().skip(1);
    let path = PathBuf::from(
        arguments
            .next()
            .ok_or_else(|| anyhow::anyhow!("usage: tile_probe <file.pdf> <page> <scale> [x,y]"))?,
    );
    let page_index: usize = arguments
        .next()
        .ok_or_else(|| anyhow::anyhow!("page?"))?
        .parse()?;
    let scale: f64 = arguments
        .next()
        .ok_or_else(|| anyhow::anyhow!("scale?"))?
        .parse()?;
    let mut tiles = Vec::new();
    for argument in arguments {
        let mut parts = argument.split(',');
        let x: u32 = parts.next().unwrap_or("0").parse()?;
        let y: u32 = parts.next().unwrap_or("0").parse()?;
        tiles.push((x, y));
    }
    if tiles.is_empty() {
        tiles = vec![(2048, 2048), (3072, 3072), (4096, 1024)];
    }

    let bytes = std::fs::read(&path)?;
    let pdf = Pdf::new(bytes).map_err(|error| anyhow::anyhow!("{error:?}"))?;
    let (scene, skipped, _info) = compile_page_at(&pdf, page_index, scale as f32)
        .map_err(|error| anyhow::anyhow!("{error:?}"))?;
    println!(
        "{} page {page_index}: {} items, {skipped} skipped, scale {scale}",
        path.display(),
        scene.items.len()
    );

    let known_all = scene
        .item_bounds()
        .iter()
        .filter(|bound| bound.is_some())
        .count();
    let _ = known_all;
    let mut renderer = GpuRenderer::new()?;
    println!("gpu: {}", renderer.adapter().name);

    for (x, y) in tiles {
        let pad = 2.0 / scale;
        let area = Rect::new(
            f64::from(x) / scale - pad,
            f64::from(y) / scale - pad,
            f64::from(x + 512) / scale + pad,
            f64::from(y + 512) / scale + pad,
        );
        let bounds = scene.item_bounds();
        let known = bounds.iter().filter(|bound| bound.is_some()).count();
        let (items, clips) = scene::kept_items(&scene, area);
        let (culled_items, culled_clips) = scene::kept_items_culled(&scene, area, &bounds);
        let region = (
            f64::from(x) / scale,
            f64::from(y) / scale,
            f64::from(x + 512) / scale,
            f64::from(y + 512) / scale,
        );
        let options = SceneOptions {
            scale,
            white_background: true,
        };
        let cpu = render_scene_region(&scene, &options, region);

        match renderer.render_page_pixels_tile(&scene, scale, (x, y), (512, 512), Some(&bounds)) {
            Ok((width, height, pixels)) => {
                let (mean, over2, max) = compare(&pixels, cpu.data_as_u8_slice());
                println!(
                    "tile {x},{y}: kept {items} items {clips} clips, culled {culled_items} items {culled_clips} clips; gpu {width}x{height} vs cpu {mean:.3} mean, {over2:.3}% over 2, max {max}"
                );
            }
            Err(error) => println!(
                "tile {x},{y}: kept {items} items {clips} clips, culled {culled_items} items {culled_clips} clips; gpu failed: {error:#}"
            ),
        }
    }
    Ok(())
}
