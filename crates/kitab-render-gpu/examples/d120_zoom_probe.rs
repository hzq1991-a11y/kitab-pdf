//! D120 zoom/parity probe: render one page at one or more scales with the
//! direct GPU path, the chunked GPU path, the CPU renderer, or the GPU mask
//! path, reporting simple pixel statistics and optionally saving PNG/PGM.
//!
//! ```text
//! d120_zoom_probe <pdf> <page0> <gpu|chunk|cpu|mask> <scale[,scale...]> [--out DIR] [--tile x,y,w,h] [--nocache]
//! ```

use std::path::{Path, PathBuf};
use std::time::Instant;

use kitab_pdf_scene::{device::compile_page, hayro_syntax::Pdf};
use kitab_render_gpu::GpuRenderer;

fn stats_rgba(pixels: &[u8]) -> (f64, f64, f64, u8, u8) {
    let mut sum = 0u64;
    let mut dark = 0u64;
    let mut white = 0u64;
    let mut min = 255u8;
    let mut max = 0u8;
    for p in pixels.chunks_exact(4) {
        let luma = ((u32::from(p[0]) + u32::from(p[1]) + u32::from(p[2])) / 3) as u8;
        sum += u64::from(luma);
        if luma < 128 {
            dark += 1;
        }
        if luma > 240 {
            white += 1;
        }
        min = min.min(luma);
        max = max.max(luma);
    }
    let n = (pixels.len() / 4).max(1) as f64;
    (
        sum as f64 / n,
        dark as f64 / n,
        white as f64 / n,
        min,
        max,
    )
}

fn stats_mask(pixels: &[u8]) -> (f64, f64, u8, u8) {
    let mut sum = 0u64;
    let mut min = 255u8;
    let mut max = 0u8;
    let mut nonzero = 0u64;
    for &p in pixels {
        sum += u64::from(p);
        min = min.min(p);
        max = max.max(p);
        if p > 0 {
            nonzero += 1;
        }
    }
    let n = pixels.len().max(1) as f64;
    (sum as f64 / n, nonzero as f64 / n, min, max)
}

fn write_png(path: &Path, pixels: &[u8], width: u32, height: u32) -> anyhow::Result<()> {
    image::save_buffer(
        path,
        pixels,
        width,
        height,
        image::ExtendedColorType::Rgba8,
    )?;
    Ok(())
}

fn write_pgm(path: &Path, pixels: &[u8], width: u32, height: u32) -> anyhow::Result<()> {
    let mut out = format!("P5\n{width} {height}\n255\n").into_bytes();
    out.extend_from_slice(pixels);
    std::fs::write(path, out)?;
    Ok(())
}

fn main() -> anyhow::Result<()> {
    let mut args = std::env::args().skip(1);
    let pdf_path = PathBuf::from(args.next().ok_or_else(|| anyhow::anyhow!("pdf?"))?);
    let page: usize = args
        .next()
        .ok_or_else(|| anyhow::anyhow!("page?"))?
        .parse()?;
    let mode = args.next().ok_or_else(|| anyhow::anyhow!("mode?"))?;
    let scales: Vec<f64> = args
        .next()
        .ok_or_else(|| anyhow::anyhow!("scales?"))?
        .split(',')
        .map(str::parse)
        .collect::<Result<_, _>>()?;
    let mut out_dir: Option<PathBuf> = None;
    let mut tile: Option<(u32, u32, u32, u32)> = None;
    let mut size_override: Option<(f32, f32)> = None;
    while let Some(flag) = args.next() {
        match flag.as_str() {
            "--out" => out_dir = Some(PathBuf::from(args.next().ok_or_else(|| anyhow::anyhow!("dir?"))?)),
            "--size" => {
                let value = args.next().ok_or_else(|| anyhow::anyhow!("size?"))?;
                let p: Vec<f32> = value.split(',').map(str::parse).collect::<Result<_, _>>()?;
                anyhow::ensure!(p.len() == 2, "size must be w,h");
                size_override = Some((p[0], p[1]));
            }
            "--tile" => {
                let value = args.next().ok_or_else(|| anyhow::anyhow!("tile?"))?;
                let p: Vec<u32> = value.split(',').map(str::parse).collect::<Result<_, _>>()?;
                anyhow::ensure!(p.len() == 4, "tile must be x,y,w,h");
                tile = Some((p[0], p[1], p[2], p[3]));
            }
            other => anyhow::bail!("unknown argument {other}"),
        }
    }
    if let Some(dir) = &out_dir {
        std::fs::create_dir_all(dir)?;
    }
    let bytes = std::fs::read(&pdf_path)?;
    let pdf = Pdf::new(bytes).map_err(|e| anyhow::anyhow!("{e:?}"))?;
    let (mut scene, skipped) = compile_page(&pdf, page).map_err(|e| anyhow::anyhow!("{e:?}"))?;
    if let Some((w, h)) = size_override {
        scene.width = w;
        scene.height = h;
    }
    println!(
        "file={} page={page} mode={mode} items={} skipped={} size={:.2}x{:.2}",
        pdf_path.display(),
        scene.items.len(),
        skipped,
        scene.width,
        scene.height
    );
    let mut renderer: Option<GpuRenderer> = None;
    for &scale in &scales {
        let started = Instant::now();
        let label = format!("s{:.4}", scale);
        match mode.as_str() {
            "gpu" => {
                let r = renderer.get_or_insert_with(|| GpuRenderer::new().expect("GPU"));
                match r.render_page_pixels(&scene, scale) {
                    Ok((w, h, pixels)) => {
                        let (mean, dark, white, min, max) = stats_rgba(&pixels);
                        println!(
                            "scale={scale:.4} mode=gpu {w}x{h} ms={:.1} mean={mean:.2} dark={dark:.4} white={white:.4} min={min} max={max}",
                            started.elapsed().as_secs_f64() * 1000.0
                        );
                        if let Some(dir) = &out_dir {
                            write_png(&dir.join(format!("gpu-{label}.png")), &pixels, w, h)?;
                        }
                    }
                    Err(e) => println!("scale={scale:.4} mode=gpu ERROR {e:#}"),
                }
            }
            "chunk" => {
                let r = renderer.get_or_insert_with(|| GpuRenderer::new().expect("GPU"));
                let bounds = scene.item_bounds();
                let result = r
                    .render_page_with_check(&scene, scale, Some(&bounds), &|| true)
                    .and_then(|image| r.read_pixels(&image).map(|p| (image.width, image.height, p)));
                match result {
                    Ok((w, h, pixels)) => {
                        let (mean, dark, white, min, max) = stats_rgba(&pixels);
                        println!(
                            "scale={scale:.4} mode=chunk {w}x{h} ms={:.1} mean={mean:.2} dark={dark:.4} white={white:.4} min={min} max={max}",
                            started.elapsed().as_secs_f64() * 1000.0
                        );
                        if let Some(dir) = &out_dir {
                            write_png(&dir.join(format!("chunk-{label}.png")), &pixels, w, h)?;
                        }
                    }
                    Err(e) => println!("scale={scale:.4} mode=chunk ERROR {e:#}"),
                }
            }
            "cpu" => {
                let options = kitab_render_cpu::native::SceneOptions {
                    scale,
                    white_background: true,
                };
                let cpu = kitab_render_cpu::native::render_scene(&scene, &options);
                let pixels = cpu.data_as_u8_slice();
                let (mean, dark, white, min, max) = stats_rgba(pixels);
                let w = (f64::from(scene.width) * scale).round() as u32;
                let h = (f64::from(scene.height) * scale).round() as u32;
                println!(
                    "scale={scale:.4} mode=cpu {w}x{h} ms={:.1} mean={mean:.2} dark={dark:.4} white={white:.4} min={min} max={max}",
                    started.elapsed().as_secs_f64() * 1000.0
                );
                if let Some(dir) = &out_dir {
                    write_png(&dir.join(format!("cpu-{label}.png")), pixels, w, h)?;
                }
            }
            "mask" => {
                let r = renderer.get_or_insert_with(|| GpuRenderer::new().expect("GPU"));
                let ink = scene.monochrome_ink().unwrap_or(0.0);
                let tint = kitab_core::MaskTint {
                    ink: [ink; 3],
                    paper: [1.0; 3],
                };
                match r.render_page_masked_with_contrast(&scene, scale, tint, 0.7, 1.0) {
                    Ok(image) => match r.read_mask(&image) {
                        Ok(pixels) => {
                            let (mean, nonzero, min, max) = stats_mask(&pixels);
                            println!(
                                "scale={scale:.4} mode=mask {}x{} ms={:.1} mean={mean:.2} nonzero={nonzero:.4} min={min} max={max}",
                                image.width,
                                image.height,
                                started.elapsed().as_secs_f64() * 1000.0
                            );
                            if let Some(dir) = &out_dir {
                                write_pgm(&dir.join(format!("mask-{label}.pgm")), &pixels, image.width, image.height)?;
                            }
                        }
                        Err(e) => println!("scale={scale:.4} mode=mask READ ERROR {e:#}"),
                    },
                    Err(e) => println!("scale={scale:.4} mode=mask ERROR {e:#}"),
                }
            }
            "tiles" => {
                let r = renderer.get_or_insert_with(|| GpuRenderer::new().expect("GPU"));
                let bounds = scene.item_bounds();
                let full_w = (f64::from(scene.width) * scale).ceil() as u32;
                let full_h = (f64::from(scene.height) * scale).ceil() as u32;
                let mut image = vec![0u8; full_w as usize * full_h as usize * 4];
                let mut count = 0usize;
                let mut errors = 0usize;
                let mut y = 0;
                while y < full_h {
                    let mut x = 0;
                    while x < full_w {
                        let w = 512.min(full_w - x);
                        let h = 512.min(full_h - y);
                        match r.render_page_pixels_tile(&scene, scale, (x, y), (w, h), Some(&bounds)) {
                            Ok((rw, rh, pixels)) => {
                                let rw = rw.min(w) as usize;
                                let rh = rh.min(h) as usize;
                                for row in 0..rh {
                                    let dst = ((y as usize + row) * full_w as usize + x as usize) * 4;
                                    let src = row * rw * 4;
                                    image[dst..dst + rw * 4].copy_from_slice(&pixels[src..src + rw * 4]);
                                }
                                count += 1;
                            }
                            Err(e) => {
                                errors += 1;
                                println!("tile {x},{y} {w}x{h} ERROR {e:#}");
                            }
                        }
                        x += 512;
                    }
                    y += 512;
                }
                let (mean, dark, white, min, max) = stats_rgba(&image);
                println!(
                    "scale={scale:.4} mode=tiles {full_w}x{full_h} tiles={count} errors={errors} ms={:.1} mean={mean:.2} dark={dark:.4} white={white:.4} min={min} max={max}",
                    started.elapsed().as_secs_f64() * 1000.0
                );
                if let Some(dir) = &out_dir {
                    write_png(&dir.join(format!("tiles-{label}.png")), &image, full_w, full_h)?;
                }
            }
            "tile" => {
                let r = renderer.get_or_insert_with(|| GpuRenderer::new().expect("GPU"));
                let (x, y, w, h) = tile.ok_or_else(|| anyhow::anyhow!("--tile required"))?;
                let bounds = scene.item_bounds();
                match r.render_page_pixels_tile(&scene, scale, (x, y), (w, h), Some(&bounds)) {
                    Ok((rw, rh, pixels)) => {
                        let (mean, dark, white, min, max) = stats_rgba(&pixels);
                        println!(
                            "scale={scale:.4} mode=tile {x},{y} {rw}x{rh} ms={:.1} mean={mean:.2} dark={dark:.4} white={white:.4} min={min} max={max}",
                            started.elapsed().as_secs_f64() * 1000.0
                        );
                        if let Some(dir) = &out_dir {
                            write_png(
                                &dir.join(format!("tile-{x}-{y}-{w}x{h}-{label}.png")),
                                &pixels,
                                rw,
                                rh,
                            )?;
                        }
                    }
                    Err(e) => println!("scale={scale:.4} mode=tile ERROR {e:#}"),
                }
            }
            other => anyhow::bail!("unknown mode {other}"),
        }
    }
    Ok(())
}
