//! R5 CPU fallback probe: overlapping two automatic multi-worker page renders.
//! Usage: pool_probe <PDF> <0-based page> <output-width> [pairs]
use kitab_pdf_scene::{device::compile_page, hayro_syntax::Pdf};
use kitab_render_cpu::native::{SceneOptions, render_with_transform_cached};
use std::sync::{Arc, Barrier};
use std::time::Instant;
use vello_cpu::kurbo::Affine;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args().skip(1);
    let input = args.next().ok_or("PDF path")?;
    let page_index: usize = args.next().ok_or("0-based page")?.parse()?;
    let output_width: u16 = args.next().unwrap_or_else(|| "800".to_string()).parse()?;
    let pairs: usize = args.next().unwrap_or_else(|| "7".to_string()).parse()?;
    let pdf = Pdf::new(std::fs::read(&input)?).map_err(|e| format!("{e:?}"))?;
    let (page, skipped) = compile_page(&pdf, page_index).map_err(|e| format!("{e:?}"))?;
    let scene = Arc::new(page);
    let scale = f64::from(output_width) / f64::from(scene.width);
    let width = output_width;
    let height = (f64::from(scene.height) * scale).round().max(1.0) as u16;
    let options = SceneOptions {
        scale,
        white_background: true,
    };
    let render = |record: &mut Vec<f64>| {
        let started = Instant::now();
        let pixels = render_with_transform_cached(
            &scene,
            &options,
            width,
            height,
            Affine::scale(scale),
            None,
        );
        let elapsed = started.elapsed().as_secs_f64() * 1000.0;
        record.push(elapsed);
        // Keep the returned work observable without allocating another output copy.
        std::hint::black_box(
            pixels
                .data_as_u8_slice()
                .iter()
                .fold(0u8, |a, &b| a.wrapping_add(b)),
        );
    };
    println!(
        "pdf={input} page={page_index} items={} skipped={skipped} target={width}x{height} pixels={} pairs={pairs} pid={}",
        scene.items.len(),
        u64::from(width) * u64::from(height),
        std::process::id()
    );
    let mut warm = Vec::new();
    render(&mut warm);
    let mut sequential = Vec::with_capacity(pairs);
    for _ in 0..pairs {
        render(&mut sequential);
    }
    let mut pair_walls = Vec::with_capacity(pairs);
    for _ in 0..pairs {
        let barrier = Barrier::new(3);
        std::thread::scope(|scope| {
            for _ in 0..2 {
                let barrier = &barrier;
                let render = &render;
                scope.spawn(move || {
                    barrier.wait();
                    let mut one = Vec::with_capacity(1);
                    render(&mut one);
                    barrier.wait();
                    std::hint::black_box(one);
                });
            }
            barrier.wait();
            let started = Instant::now();
            barrier.wait();
            pair_walls.push(started.elapsed().as_secs_f64() * 1000.0);
        });
    }
    sequential.sort_by(f64::total_cmp);
    pair_walls.sort_by(f64::total_cmp);
    let median = |v: &[f64]| v[v.len() / 2];
    println!(
        "warm_ms={:.3} sequential_median_ms={:.3} pair_wall_median_ms={:.3} overlap_ratio={:.3} all_sequential_ms={sequential:.3?} all_pair_wall_ms={pair_walls:.3?}",
        warm[0],
        median(&sequential),
        median(&pair_walls),
        median(&sequential) / median(&pair_walls)
    );
    if let Ok(hold) = std::env::var("KITAB_POOL_PROBE_SLEEP_MS") {
        let hold: u64 = hold.parse()?;
        std::thread::sleep(std::time::Duration::from_millis(2200));
        let mut trim_warm = Vec::new();
        render(&mut trim_warm);
        println!("trim_warm_ms={:.3} post_trim_hold_ms={hold}", trim_warm[0]);
        std::thread::sleep(std::time::Duration::from_millis(hold));
    }
    Ok(())
}
