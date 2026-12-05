//! Review-only probe: merge adjacent equal clip scopes, then compare pixels and timings.
//! Does not change the scene compiler or the application's rendering path.
use anyhow::{Context as _, Result};
use kitab_pdf_scene::{FillRule, Item, PageScene, device::compile_page, hayro_syntax::Pdf};
use kitab_render_cpu::native::{SceneOptions, render_scene};
use kitab_render_gpu::GpuRenderer;
use std::{fmt::Write as _, path::PathBuf, time::Instant};
use vello::kurbo::BezPath;

fn coalesce(page: &PageScene) -> PageScene {
    let mut items = Vec::with_capacity(page.items.len());
    let mut clips: Vec<(BezPath, FillRule)> = Vec::new();
    let mut index = 0;
    while index < page.items.len() {
        match &page.items[index] {
            Item::PushClip { path, rule } => clips.push((path.clone(), *rule)),
            Item::PopClip => {
                if let (Some((current, current_rule)), Some(Item::PushClip { path: next, rule })) =
                    (clips.last(), page.items.get(index + 1))
                {
                    if current == next && current_rule == rule {
                        // Keep the same clip open across adjacent sibling scopes.
                        // The bodies and their ordering remain unchanged.
                        index += 2;
                        continue;
                    }
                }
                clips.pop();
            }
            _ => {}
        }
        items.push(page.items[index].clone());
        index += 1;
    }
    PageScene {
        width: page.width,
        height: page.height,
        items,
    }
}

fn delta(a: &[u8], b: &[u8]) -> (usize, u8, f64) {
    assert_eq!(a.len(), b.len());
    let mut changed = 0;
    let mut maximum = 0;
    let mut sum = 0u64;
    for (&x, &y) in a.iter().zip(b) {
        let d = x.abs_diff(y);
        changed += usize::from(d != 0);
        maximum = maximum.max(d);
        sum += u64::from(d);
    }
    (changed, maximum, sum as f64 / a.len().max(1) as f64)
}

fn main() -> Result<()> {
    let mut args = std::env::args().skip(1);
    let input = PathBuf::from(args.next().context("PDF path")?);
    let page_index = args.next().context("1-based page")?.parse::<usize>()? - 1;
    let output = PathBuf::from(args.next().context("output directory")?);
    println!(
        "Pipeline review: {} page {} -> {}",
        input.display(),
        page_index + 1,
        output.display()
    );
    std::fs::create_dir_all(&output)?;
    let started = Instant::now();
    let pdf = Pdf::new(std::fs::read(&input)?).map_err(|e| anyhow::anyhow!("{e:?}"))?;
    let (original, skipped) =
        compile_page(&pdf, page_index).map_err(|e| anyhow::anyhow!("{e:?}"))?;
    let compile_ms = started.elapsed().as_secs_f64() * 1000.0;
    let started = Instant::now();
    let merged = coalesce(&original);
    let merge_ms = started.elapsed().as_secs_f64() * 1000.0;
    let clips = |page: &PageScene| {
        page.items
            .iter()
            .filter(|x| matches!(x, Item::PushClip { .. }))
            .count()
    };
    let mut report = format!(
        "compile_ms={compile_ms:.3}\nskipped={skipped}\noriginal_items={}\noriginal_clips={}\nmerged_items={}\nmerged_clips={}\nmerge_ms={merge_ms:.3}\n",
        original.items.len(),
        clips(&original),
        merged.items.len(),
        clips(&merged)
    );
    print!("{report}");
    let pages = [&original, &merged];
    let bounds = [original.item_bounds(), merged.item_bounds()];
    let mut renderer = GpuRenderer::new()?;
    writeln!(report, "adapter={}", renderer.adapter().name)?;
    for scale in [1.0, 1.31, 2.0] {
        let mut times = [Vec::new(), Vec::new()];
        let mut scene_times = [Vec::new(), Vec::new()];
        let mut chunks = [0, 0];
        let mut pixels: [Vec<u8>; 2] = [Vec::new(), Vec::new()];
        for sample in 0..8 {
            for variant in [sample % 2, 1 - sample % 2] {
                renderer.release_textures();
                let started = Instant::now();
                let image =
                    renderer.render_page_with(pages[variant], scale, Some(&bounds[variant]))?;
                let ms = started.elapsed().as_secs_f64() * 1000.0;
                let stats = renderer.chunk_stats();
                if sample > 0 {
                    times[variant].push(ms);
                    scene_times[variant].push(stats.scene_us as f64 / 1000.0);
                }
                chunks[variant] = stats.chunks;
                if sample == 7 {
                    pixels[variant] = renderer.read_pixels(&image)?;
                    image::save_buffer(
                        output.join(format!(
                            "scale-{scale}-{}.png",
                            ["original", "merged"][variant]
                        )),
                        &pixels[variant],
                        image.width,
                        image.height,
                        image::ExtendedColorType::Rgba8,
                    )?;
                }
            }
        }
        for values in times.iter_mut().chain(scene_times.iter_mut()) {
            values.sort_by(f64::total_cmp);
        }
        let (changed, maximum, mean) = delta(&pixels[0], &pixels[1]);
        let line = format!(
            "scale={scale} original_ms={:.3} merged_ms={:.3} original_scene_ms={:.3} merged_scene_ms={:.3} original_chunks={} merged_chunks={} changed_channels={changed} max_diff={maximum} mean_diff={mean:.8}",
            times[0][3], times[1][3], scene_times[0][3], scene_times[1][3], chunks[0], chunks[1]
        );
        println!("{line}");
        writeln!(report, "{line}")?;
    }
    let options = SceneOptions {
        scale: 1.0,
        white_background: true,
    };
    let a = render_scene(&original, &options);
    let b = render_scene(&merged, &options);
    let (changed, maximum, mean) = delta(a.data_as_u8_slice(), b.data_as_u8_slice());
    writeln!(
        report,
        "cpu_scale1_changed={changed} cpu_max_diff={maximum} cpu_mean_diff={mean:.8}"
    )?;
    println!("CPU scale 1: changed={changed} max={maximum} mean={mean:.8}");
    std::fs::write(output.join("report.txt"), report)?;
    Ok(())
}
