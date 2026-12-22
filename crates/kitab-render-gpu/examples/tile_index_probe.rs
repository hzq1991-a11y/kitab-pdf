//! Compare the legacy per-tile bounds scan with the immutable spatial index.
//!
//! `cargo run --release -p kitab-render-gpu --example tile_index_probe -- <pdf> <zero-based-page> <scale>`
//!
//! Reports index build time, CPU scene preparation time per tile, item counts,
//! and exact RGBA parity for the tiles that are actually rendered.

use std::path::PathBuf;
use std::time::Instant;

use anyhow::{Context as _, Result};
use kitab_pdf_scene::{device::compile_page_at, hayro_syntax::Pdf};
use kitab_render_gpu::{GpuRenderer, scene};
use vello::kurbo::{Affine, Rect};

fn median(values: &mut [f64]) -> f64 {
    values.sort_by(f64::total_cmp);
    values[values.len() / 2]
}

fn main() -> Result<()> {
    let mut args = std::env::args().skip(1);
    let path = PathBuf::from(args.next().context("usage: tile_index_probe <pdf> <page> <scale>")?);
    let page: usize = args.next().context("page?")?.parse()?;
    let scale: f64 = args.next().context("scale?")?.parse()?;
    let rounds: usize = args.next().map_or(Ok(5), |s| s.parse())?;
    let started = Instant::now();
    let pdf = Pdf::new(std::fs::read(&path)?).map_err(|error| anyhow::anyhow!("{error:?}"))?;
    let (page_scene, skipped, _) = compile_page_at(&pdf, page, scale as f32)
        .map_err(|error| anyhow::anyhow!("{error:?}"))?;
    let compile_ms = started.elapsed().as_secs_f64() * 1000.0;
    let started = Instant::now();
    let bounds = page_scene.item_bounds();
    let bounds_ms = started.elapsed().as_secs_f64() * 1000.0;
    let started = Instant::now();
    let index = scene::SceneIndex::new(&page_scene);
    let index_ms = started.elapsed().as_secs_f64() * 1000.0;
    println!(
        "{} page {page} at {scale}: {} items, {skipped} skipped, compile {compile_ms:.2} ms, bounds {bounds_ms:.2} ms, index {index_ms:.2} ms valid={}",
        path.display(),
        page_scene.items.len(),
        index.is_valid()
    );
    anyhow::ensure!(index.is_valid(), "probe scene has malformed scopes");
    let mut renderer = GpuRenderer::new()?;
    println!("gpu: {}", renderer.adapter().name);
    let width = (f64::from(page_scene.width) * scale).ceil() as u32;
    let height = (f64::from(page_scene.height) * scale).ceil() as u32;
    let mut tiles = Vec::new();
    for y in (0..height).step_by(512) {
        for x in (0..width).step_by(512) {
            tiles.push((x, y));
        }
    }
    // Keep the report bounded for large pages; this still covers dense and
    // sparse areas of the examples used by the R0 pipeline replay.
    if tiles.len() > 24 {
        let stride = tiles.len().div_ceil(24);
        tiles = tiles.into_iter().step_by(stride).collect();
    }
    let mut legacy_us = Vec::new();
    let mut indexed_us = Vec::new();
    let mut old_items = 0usize;
    let mut exact = 0usize;
    let mut same_error = 0usize;
    let mut mismatched_error = 0usize;
    let mut compared = 0usize;
    let mut max_diff = 0u8;
    for &(x, y) in &tiles {
        let pad = 2.0 / scale;
        let area = Rect::new(
            f64::from(x) / scale - pad,
            f64::from(y) / scale - pad,
            f64::from(x + 512) / scale + pad,
            f64::from(y + 512) / scale + pad,
        );
        let root = Affine::translate((-(f64::from(x)), -(f64::from(y)))) * Affine::scale(scale);
        let (items, clips) = scene::kept_items_culled(&page_scene, area, &bounds);
        old_items += items + clips;
        // Warm blobs/payloads before taking the preparation timings.
        for _ in 0..rounds {
            let start = Instant::now();
            let old = scene::to_vello_tile_culled_payloads(
                &page_scene, root, area, &bounds, None,
            );
            if old.is_ok() {
                legacy_us.push(start.elapsed().as_secs_f64() * 1_000_000.0);
            }
            let start = Instant::now();
            let new = scene::to_vello_tile_indexed_payloads(
                &page_scene, root, area, &index, None,
            );
            if new.is_ok() {
                indexed_us.push(start.elapsed().as_secs_f64() * 1_000_000.0);
            }
        }
        let old = renderer.render_tile_with_check_payloads(
            &page_scene,
            scale,
            (x, y),
            (512, 512),
            Some(&bounds),
            &|| true,
            None,
        );
        let new = renderer.render_tile_indexed_with_check_payloads(
            &page_scene,
            scale,
            (x, y),
            (512, 512),
            &index,
            &|| true,
            None,
        );
        match (old, new) {
            (Ok(old), Ok(new)) => {
                compared += 1;
                let old_pixels = renderer.read_pixels(&old)?;
                let new_pixels = renderer.read_pixels(&new)?;
                if old_pixels == new_pixels {
                    exact += 1;
                } else {
                    let mut tile_max = 0u8;
                    let mut differing = 0usize;
                    for (a, b) in old_pixels.iter().zip(&new_pixels) {
                        max_diff = max_diff.max(a.abs_diff(*b));
                        tile_max = tile_max.max(a.abs_diff(*b));
                        differing += usize::from(a != b);
                    }
                    let old_again = renderer.render_tile_with_check_payloads(
                        &page_scene,
                        scale,
                        (x, y),
                        (512, 512),
                        Some(&bounds),
                        &|| true,
                        None,
                    )?;
                    let old_again_pixels = renderer.read_pixels(&old_again)?;
                    println!(
                        "tile {x:>4},{y:>4} DIFF channels {differing}/{} max {tile_max}; legacy repeat identical {}",
                        old_pixels.len(),
                        old_again_pixels == old_pixels,
                    );
                }
                println!("tile {x:>4},{y:>4} compared rendered RGBA");
            }
            (Err(old), Err(new)) if old.to_string() == new.to_string() => {
                same_error += 1;
                println!("tile {x:>4},{y:>4} both reject: {old}");
            }
            (Err(old), Err(new)) => {
                mismatched_error += 1;
                println!("tile {x:>4},{y:>4} DIFFERENT REJECTIONS old={old} new={new}");
            }
            (old, new) => {
                mismatched_error += 1;
                println!(
                    "tile {x:>4},{y:>4} OUTCOME MISMATCH old={:?} new={:?}",
                    old.as_ref().map(|_| "rendered").map_err(|e| e.to_string()),
                    new.as_ref().map(|_| "rendered").map_err(|e| e.to_string()),
                );
            }
        }
        println!(
            "tile {x:>4},{y:>4} legacy keeps {items:>6} items and {clips:>5} clip pushes"
        );
    }
    println!(
        "prepare legacy median {:.3} ms ({} samples), indexed median {:.3} ms ({} samples); tiles {} compared {compared} exact {exact} max_diff {max_diff} both_reject {same_error} mismatched {mismatched_error}; legacy kept-items sum {old_items}",
        median(&mut legacy_us) / 1000.0,
        legacy_us.len(),
        median(&mut indexed_us) / 1000.0,
        indexed_us.len(),
        tiles.len(),
    );
    // The legacy path itself is not byte-repeatable on this adapter (observed
    // a one-channel, one-level rounding difference), so parity allows that
    // same one-level rounding envelope while requiring identical rejections.
    anyhow::ensure!(max_diff <= 1 && mismatched_error == 0, "indexed GPU tiles differ from legacy");
    Ok(())
}
