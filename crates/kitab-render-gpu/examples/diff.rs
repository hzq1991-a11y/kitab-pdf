//! Diagnostic: render one page three ways — GPU (vello + Direct3D 12), CPU
//! (`kitab-render-cpu`) and hayro's own rasterizer, the quality reference in
//! `pdf/specs/12-quality-gates.md` — then report how they disagree.
//!
//! ```text
//! cargo run --release -p kitab-render-gpu --example diff -- [--scale S] [--page N] <fixture.pdf>
//! ```
//!
//! `target/diff/` gets `cpu.png`, `gpu.png`, `hayro.png` and `diff.png`
//! (GPU/CPU difference ×16 on grey).

use std::path::PathBuf;

use kitab_pdf_scene::{device::compile_page, hayro_syntax::Pdf};
use kitab_render_cpu::native::{SceneOptions, render_scene};
use kitab_render_gpu::GpuRenderer;

/// How two renders of the same page disagree.
struct Metrics {
    mean_abs: f64,
    over_2: f64,
    over_32: f64,
    max: u8,
}

fn metrics(reference: &[u8], ours: &[u8], pixels: usize) -> Metrics {
    let mut sum = 0u64;
    let mut over_2 = 0u64;
    let mut over_32 = 0u64;
    let mut max = 0u8;
    for pixel in 0..pixels {
        let mut pixel_max = 0u8;
        for channel in 0..3 {
            let difference = reference[pixel * 4 + channel].abs_diff(ours[pixel * 4 + channel]);
            pixel_max = pixel_max.max(difference);
            sum += u64::from(difference);
        }
        max = max.max(pixel_max);
        if pixel_max > 2 {
            over_2 += 1;
        }
        if pixel_max > 32 {
            over_32 += 1;
        }
    }
    Metrics {
        mean_abs: sum as f64 / (pixels.max(1) * 3) as f64,
        over_2: 100.0 * over_2 as f64 / pixels.max(1) as f64,
        over_32: 100.0 * over_32 as f64 / pixels.max(1) as f64,
        max,
    }
}

fn main() -> anyhow::Result<()> {
    let mut scale = 1.0f64;
    let mut page_index = 0usize;
    let mut fixture: Option<PathBuf> = None;
    let mut flatten = false;
    let mut items = false;
    let mut no_clips = false;
    let mut take = usize::MAX;
    let mut synthetic: Option<usize> = None;
    let mut depth_report = false;
    let mut pattern = 0usize;
    let mut arguments = std::env::args().skip(1);
    while let Some(argument) = arguments.next() {
        match argument.as_str() {
            "--scale" => scale = arguments.next().unwrap_or_default().parse()?,
            "--page" => page_index = arguments.next().unwrap_or_default().parse()?,
            // Re-draw every glyph as a plain path fill of its transformed
            // outline, which isolates "two rasterizers antialias small paths
            // differently" from "the two backends handle a nested transform
            // differently".
            "--flatten-glyphs" => flatten = true,
            "--items" => items = true,
            "--no-clips" => no_clips = true,
            "--take" => take = arguments.next().unwrap_or_default().parse()?,
            "--depth" => depth_report = true,
            "--pattern" => pattern = arguments.next().unwrap_or_default().parse()?,
            "--synthetic" => {
                synthetic = Some(arguments.next().unwrap_or_default().parse()?);
            }
            other => fixture = Some(PathBuf::from(other)),
        }
    }
    let Some(fixture) = fixture else {
        anyhow::bail!("usage: diff [--scale S] [--page N] [--flatten-glyphs] <fixture.pdf>");
    };

    let bytes = std::fs::read(&fixture)?;
    let pdf = Pdf::new(bytes).map_err(|error| anyhow::anyhow!("{error:?}"))?;
    let (mut scene, skipped) =
        compile_page(&pdf, page_index).map_err(|error| anyhow::anyhow!("{error:?}"))?;
    if flatten {
        scene = flatten_glyphs(scene);
    }
    println!(
        "{} page {page_index}: {} items, {skipped} skipped{}",
        fixture.display(),
        scene.items.len(),
        if flatten { " (glyphs flattened)" } else { "" }
    );

    // `--items`: what the page is made of. A page with a six-figure item count
    // is worth knowing about before blaming the rasterizer (M02632: page 9 of
    // ZZZ4 has 233k items and vello drew it black).
    if pattern > 0 {
        let mut text = String::new();
        for item in scene.items.iter().take(pattern) {
            text.push(match item {
                kitab_pdf_scene::Item::PushClip { .. } => 'P',
                kitab_pdf_scene::Item::PopClip => 'O',
                kitab_pdf_scene::Item::Fill { .. } => 'F',
                kitab_pdf_scene::Item::Stroke { .. } => 'S',
                kitab_pdf_scene::Item::Glyph { .. } => 'G',
                kitab_pdf_scene::Item::Image { .. } => 'I',
                kitab_pdf_scene::Item::PushGroup { .. } => 'C',
                kitab_pdf_scene::Item::PopGroup => 'c',
                kitab_pdf_scene::Item::PushMask(_) => 'M',
                kitab_pdf_scene::Item::PopMask => 'm',
            });
        }
        println!("pattern: {text}");
    }
    if depth_report {
        // How the clip layers are arranged: nested deep (depth), or many
        // shallow ones, and how many of them are the same path over and over.
        let mut depth = 0i64;
        let mut max_depth = 0i64;
        let mut pushes = 0usize;
        let mut distinct = std::collections::HashSet::new();
        for item in &scene.items {
            match item {
                kitab_pdf_scene::Item::PushClip { path, rule } => {
                    depth += 1;
                    pushes += 1;
                    max_depth = max_depth.max(depth);
                    let mut hash = 1469598103934665603u64
                        ^ u64::from(*rule == kitab_pdf_scene::FillRule::EvenOdd);
                    let mut mix = |value: f64, hash: &mut u64| {
                        *hash ^= value.to_bits();
                        *hash = hash.wrapping_mul(1099511628211);
                    };
                    for element in path.elements() {
                        match element {
                            vello::kurbo::PathEl::MoveTo(p) | vello::kurbo::PathEl::LineTo(p) => {
                                mix(p.x, &mut hash);
                                mix(p.y, &mut hash);
                            }
                            vello::kurbo::PathEl::QuadTo(a, b) => {
                                mix(a.x, &mut hash);
                                mix(a.y, &mut hash);
                                mix(b.x, &mut hash);
                                mix(b.y, &mut hash);
                            }
                            vello::kurbo::PathEl::CurveTo(a, b, c) => {
                                mix(a.x, &mut hash);
                                mix(a.y, &mut hash);
                                mix(b.x, &mut hash);
                                mix(b.y, &mut hash);
                                mix(c.x, &mut hash);
                                mix(c.y, &mut hash);
                            }
                            vello::kurbo::PathEl::ClosePath => mix(-1.0, &mut hash),
                        }
                    }
                    distinct.insert(hash);
                }
                kitab_pdf_scene::Item::PopClip => depth -= 1,
                _ => {}
            }
        }
        println!(
            "clips: {pushes} pushes, max depth {max_depth}, {} distinct paths",
            distinct.len()
        );
    }
    if take != usize::MAX {
        // Keep the first `take` items, cut where the clip depth is back to zero,
        // so the truncated scene is still balanced.
        let mut depth = 0i32;
        let mut cut = 0usize;
        for (index, item) in scene.items.iter().enumerate() {
            match item {
                kitab_pdf_scene::Item::PushClip { .. } => depth += 1,
                kitab_pdf_scene::Item::PopClip => depth -= 1,
                _ => {}
            }
            if depth == 0 && index + 1 >= take {
                cut = index + 1;
                break;
            }
        }
        if cut > 0 {
            scene.items.truncate(cut);
        }
        println!("truncated to {} items", scene.items.len());
    }
    if no_clips {
        // Does the page draw correctly once the clip layers are out of the way?
        scene.items.retain(|item| {
            !matches!(
                item,
                kitab_pdf_scene::Item::PushClip { .. } | kitab_pdf_scene::Item::PopClip
            )
        });
        println!("clips dropped: {} items left", scene.items.len());
    }
    if items {
        let (mut fills, mut strokes, mut glyphs, mut images) = (0, 0, 0, 0);
        let (mut clips, mut groups, mut masks) = (0, 0, 0);
        for item in &scene.items {
            match item {
                kitab_pdf_scene::Item::Fill { .. } => fills += 1,
                kitab_pdf_scene::Item::Stroke { .. } => strokes += 1,
                kitab_pdf_scene::Item::Glyph { .. } => glyphs += 1,
                kitab_pdf_scene::Item::Image { .. } => images += 1,
                kitab_pdf_scene::Item::PushClip { .. } | kitab_pdf_scene::Item::PopClip => {
                    clips += 1
                }
                kitab_pdf_scene::Item::PushGroup { .. } | kitab_pdf_scene::Item::PopGroup => {
                    groups += 1
                }
                kitab_pdf_scene::Item::PushMask(_) | kitab_pdf_scene::Item::PopMask => masks += 1,
            }
        }
        println!(
            "items: fills {fills}, strokes {strokes}, glyphs {glyphs}, images {images}, clips {clips}, groups {groups}, masks {masks}"
        );
    }

    // `--synthetic N`: N small filled circles on a page — the smallest scene
    // that can be scaled until vello's encoder gives up, to measure where a
    // page stops being drawable on the GPU (M02632).
    if let Some(count) = synthetic {
        use kitab_pdf_scene::{Color, FillRule, Item, PageScene, Paint};
        use vello::kurbo::{Circle, Shape};
        let mut items = Vec::with_capacity(count);
        for index in 0..count {
            let x = 20.0 + (index % 60) as f64 * 9.5;
            let y = 20.0 + (index / 60) as f64 * 9.5;
            items.push(Item::Fill {
                path: Circle::new((x, y), 3.0).to_path(0.1),
                paint: Paint::Solid(Color {
                    rgba: [0.0, 0.0, 0.0, 1.0],
                }),
                rule: FillRule::NonZero,
            });
        }
        let page = PageScene {
            width: 612.0,
            height: 792.0,
            items,
        };
        let mut renderer = GpuRenderer::new()?;
        let started = std::time::Instant::now();
        let (width, height, pixels) = renderer.render_page_pixels(&page, 1.0)?;
        let dark = pixels.chunks_exact(4).filter(|p| p[0] < 128).count();
        println!(
            "synthetic {count} circles -> {width}x{height} in {:.1} ms, {dark} dark pixels",
            started.elapsed().as_secs_f64() * 1000.0
        );
        return Ok(());
    }

    let mut renderer = GpuRenderer::new()?;
    println!("gpu: {}", renderer.adapter().name);
    let started = std::time::Instant::now();
    let (width, height, gpu) = renderer.render_page_pixels(&scene, scale)?;
    let gpu_first = started.elapsed();
    let started = std::time::Instant::now();
    let _ = renderer.render_page_pixels(&scene, scale)?;
    let gpu_second = started.elapsed();
    println!(
        "gpu {}x{}: first {:.2} ms (warm-up), second {:.2} ms incl. readback",
        width,
        height,
        gpu_first.as_secs_f64() * 1000.0,
        gpu_second.as_secs_f64() * 1000.0
    );

    let started = std::time::Instant::now();
    let cpu = render_scene(
        &scene,
        &SceneOptions {
            scale,
            white_background: true,
        },
    );
    let cpu_time = started.elapsed();
    let cpu = cpu.data_as_u8_slice().to_vec();
    println!("cpu: {:.2} ms", cpu_time.as_secs_f64() * 1000.0);

    let reference = hayro::render(
        pdf.pages().get(page_index).expect("page"),
        &hayro::RenderCache::new(),
        &hayro::hayro_interpret::InterpreterSettings::default(),
        &hayro::RenderSettings::default(),
        &hayro::PixmapSettings {
            x_scale: scale as f32,
            y_scale: scale as f32,
            bg_color: hayro::vello_cpu::peniko::Color::WHITE,
        },
    );
    let reference_width = u32::from(reference.width());
    let reference_height = u32::from(reference.height());
    let reference = reference.data_as_u8_slice().to_vec();
    println!("{width}x{height} (gpu), {reference_width}x{reference_height} (hayro)");

    let directory = PathBuf::from("target/diff");
    std::fs::create_dir_all(&directory)?;
    let save = |name: &str, pixels: &[u8], w: u32, h: u32| -> anyhow::Result<()> {
        let path = directory.join(name);
        image::save_buffer(&path, pixels, w, h, image::ExtendedColorType::Rgba8)?;
        Ok(())
    };
    save("cpu.png", &cpu, width, height)?;
    save("gpu.png", &gpu, width, height)?;
    save("hayro.png", &reference, reference_width, reference_height)?;

    // hayro rounds the page box differently (841 against our 842), so compare the
    // common top-left rectangle.
    let common_width = width.min(reference_width);
    let common_height = height.min(reference_height);
    let crop = |pixels: &[u8], w: u32| -> Vec<u8> {
        let mut cropped = Vec::with_capacity((common_width * common_height * 4) as usize);
        for row in 0..common_height {
            let start = ((row * w + 0) * 4) as usize;
            cropped.extend_from_slice(&pixels[start..start + (common_width * 4) as usize]);
        }
        cropped
    };
    let cpu_common = crop(&cpu, width);
    let gpu_common = crop(&gpu, width);
    let reference_common = crop(&reference, reference_width);

    let pixels = (common_width * common_height) as usize;
    for (name, a, b) in [
        ("gpu vs cpu", &gpu_common, &cpu_common),
        ("hayro vs cpu", &reference_common, &cpu_common),
        ("hayro vs gpu", &reference_common, &gpu_common),
    ] {
        let result = metrics(a, b, pixels);
        println!(
            "{name:<14} mean_abs={:.4} over2={:.3}% over32={:.3}% max={}",
            result.mean_abs, result.over_2, result.over_32, result.max
        );
    }

    // Amplified GPU/CPU difference on a grey field, so a faint disagreement shows.
    let mut difference_image = vec![128u8; pixels * 4];
    let mut worst: Vec<(u8, usize)> = Vec::new();
    for pixel in 0..pixels {
        let mut pixel_max = 0u8;
        for channel in 0..3 {
            let difference =
                cpu_common[pixel * 4 + channel].abs_diff(gpu_common[pixel * 4 + channel]);
            pixel_max = pixel_max.max(difference);
            difference_image[pixel * 4 + channel] =
                128u8.saturating_add(difference.saturating_mul(16));
        }
        if pixel_max > 8 {
            worst.push((pixel_max, pixel));
        }
    }
    save("diff.png", &difference_image, common_width, common_height)?;
    worst.sort_unstable_by(|a, b| b.0.cmp(&a.0));
    for (delta, pixel) in worst.iter().take(8) {
        let index = pixel * 4;
        println!(
            "  ({},{}) delta {delta}: cpu [{},{},{}] gpu [{},{},{}] hayro [{},{},{}]",
            pixel % common_width as usize,
            pixel / common_width as usize,
            cpu_common[index],
            cpu_common[index + 1],
            cpu_common[index + 2],
            gpu_common[index],
            gpu_common[index + 1],
            gpu_common[index + 2],
            reference_common[index],
            reference_common[index + 1],
            reference_common[index + 2]
        );
    }
    Ok(())
}

/// Turn every glyph into a plain fill of its already-transformed outline.
fn flatten_glyphs(mut scene: kitab_pdf_scene::PageScene) -> kitab_pdf_scene::PageScene {
    use kitab_pdf_scene::{FillRule, Item};
    scene.items = scene
        .items
        .into_iter()
        .map(|item| match item {
            Item::Glyph {
                mut outline,
                transform,
                paint,
            } => {
                let mut outline = std::sync::Arc::unwrap_or_clone(outline);
                outline.apply_affine(transform);
                Item::Fill {
                    path: outline,
                    paint,
                    rule: FillRule::NonZero,
                }
            }
            other => other,
        })
        .collect();
    scene
}
