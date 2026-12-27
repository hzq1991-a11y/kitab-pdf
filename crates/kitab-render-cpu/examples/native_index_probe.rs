//! Measure CPU fallback tiles with the shared spatial index versus the old
//! full-page walk. Uses quarter-turn transforms, the path that needs fallback.
//!
//! `cargo run --release -p kitab-render-cpu --example native_index_probe -- <pdf> <page> <scale>`
use std::sync::Arc;
use std::time::Instant;

use kitab_pdf_scene::{SceneIndex, device::compile_page_at, hayro_syntax::Pdf};
use kitab_render_cpu::image_cache::ImagePixmapCache;
use kitab_render_cpu::native::{
    SceneOptions, render_with_transform_cached, render_with_transform_indexed_cached,
};
use vello_cpu::kurbo::Affine;

fn median(values: &mut [f64]) -> f64 {
    values.sort_by(f64::total_cmp);
    values[values.len() / 2]
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args().skip(1);
    let path = std::path::PathBuf::from(
        args.next()
            .ok_or("usage: native_index_probe <pdf> <page> <scale>")?,
    );
    let page_index: usize = args.next().ok_or("page?")?.parse()?;
    let scale: f64 = args.next().ok_or("scale?")?.parse()?;
    let rounds: usize = args.next().map_or(Ok(3), |value| value.parse())?;
    let pdf = Pdf::new(std::fs::read(&path)?).map_err(|error| format!("{error:?}"))?;
    let (scene, skipped, _) =
        compile_page_at(&pdf, page_index, scale as f32).map_err(|error| format!("{error:?}"))?;
    let scene = Arc::new(scene);
    let started = Instant::now();
    let index = SceneIndex::new(&scene);
    println!(
        "{} page {page_index} scale {scale}: {} items, {skipped} skipped; index built in {:.2} ms valid={}",
        path.display(),
        scene.items.len(),
        started.elapsed().as_secs_f64() * 1000.0,
        index.is_valid()
    );
    if !index.is_valid() {
        return Err("malformed synthetic probe scene".into());
    }
    let turn = Affine::new([0.0, 1.0, -1.0, 0.0, f64::from(scene.height), 0.0]);
    let width: u16 = (f64::from(scene.height) * scale).ceil() as u16;
    let height: u16 = (f64::from(scene.width) * scale).ceil() as u16;
    let options = SceneOptions {
        scale,
        white_background: true,
    };
    let cache = ImagePixmapCache::default();
    let origins: Vec<(f64, f64)> = [
        (0.0, 0.0),
        (width as f64 * 0.25, height as f64 * 0.25),
        (width as f64 * 0.3, height as f64 * 0.55),
        (width as f64 * 0.6, height as f64 * 0.3),
        (width as f64 * 0.7, height as f64 * 0.6),
    ]
    .into_iter()
    .map(|(x, y)| ((x as u32 & !511) as f64, (y as u32 & !511) as f64))
    .collect();
    let tile_count = origins.len();
    let mut old_all = Vec::new();
    let mut new_all = Vec::new();
    for (tx, ty) in origins {
        let base = Affine::translate((-tx, -ty)) * Affine::scale(scale) * turn;
        let old = render_with_transform_cached(&scene, &options, 512, 512, base, Some(&cache));
        let new = render_with_transform_indexed_cached(
            &scene,
            &options,
            512,
            512,
            base,
            Some(&cache),
            &index,
        );
        if old.data_as_u8_slice() != new.data_as_u8_slice() {
            return Err(format!("CPU indexed pixels differ at tile ({tx},{ty})").into());
        }
        let mut old_ms = Vec::new();
        let mut new_ms = Vec::new();
        for _ in 0..rounds {
            let start = Instant::now();
            std::hint::black_box(render_with_transform_cached(
                &scene,
                &options,
                512,
                512,
                base,
                Some(&cache),
            ));
            old_ms.push(start.elapsed().as_secs_f64() * 1000.0);
            let start = Instant::now();
            std::hint::black_box(render_with_transform_indexed_cached(
                &scene,
                &options,
                512,
                512,
                base,
                Some(&cache),
                &index,
            ));
            new_ms.push(start.elapsed().as_secs_f64() * 1000.0);
        }
        let old_m = median(&mut old_ms);
        let new_m = median(&mut new_ms);
        old_all.push(old_m);
        new_all.push(new_m);
        println!(
            "tile ({tx},{ty}) rotated90: legacy {old_m:.2} ms -> indexed {new_m:.2} ms ({}x), byte-identical",
            old_m / new_m
        );
    }
    println!(
        "all {} rotated CPU tiles byte-identical; median legacy {:.2} ms -> indexed {:.2} ms ({:.2}x)",
        tile_count,
        median(&mut old_all),
        median(&mut new_all),
        median(&mut old_all) / median(&mut new_all),
    );
    Ok(())
}
