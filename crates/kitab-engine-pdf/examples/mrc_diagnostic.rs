//! Independent MRC page comparison, with compile/raster cost and GPU tile checks.
//! Usage: mrc_diagnostic <pdf> <output-dir>
use kitab_core::{RenderRequest, TilePx};
use kitab_engine_mupdf::MupdfEngine;
use kitab_pdf_scene::{Item, device::compile_page_at, hayro_syntax::Pdf};
use kitab_render_cpu::native::{SceneOptions, render_scene};
use kitab_render_gpu::GpuRenderer;
use kitab_ui::engine::DocEngine;
use std::{path::PathBuf, time::Instant};

fn metrics(a: &[u8], b: &[u8], width: u32, region: Option<(u32, u32, u32, u32)>) -> (f64, u8) {
    let height = a.len() / 4 / width as usize;
    let (x0, y0, w, h) = region.unwrap_or((0, 0, width, height as u32));
    let mut sum = 0u64;
    let mut max = 0;
    for y in y0..(y0 + h).min(height as u32) {
        for x in x0..(x0 + w).min(width) {
            let i = ((y * width + x) * 4) as usize;
            for c in 0..3 {
                let d = a[i + c].abs_diff(b[i + c]);
                sum += u64::from(d);
                max = max.max(d);
            }
        }
    }
    (sum as f64 / f64::from(w * h * 3), max)
}
fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args().skip(1);
    let path = PathBuf::from(args.next().ok_or("PDF required")?);
    let out = PathBuf::from(args.next().ok_or("output dir required")?);
    std::fs::create_dir_all(&out)?;
    println!("START MRC diagnostic {}", path.display());
    let pdf = Pdf::new(std::fs::read(&path)?).map_err(|e| format!("{e:?}"))?;
    let mut times = Vec::new();
    let mut last = None;
    for _ in 0..4 {
        let started = Instant::now();
        let result = compile_page_at(&pdf, 0, 2.0).map_err(|e| format!("{e:?}"))?;
        times.push(started.elapsed().as_secs_f64() * 1000.0);
        last = Some(result);
    }
    let (scene, skipped, info) = last.unwrap();
    println!(
        "compile_ms={times:?} bytes={} skipped={skipped} diagnostics={:?}",
        info.image_bytes, info.diagnostics
    );
    for item in &scene.items {
        if let Item::Image {
            width,
            height,
            matrix,
            ..
        } = item
        {
            println!("image={width}x{height} matrix={matrix:?}");
        }
    }
    assert_eq!(info.diagnostics.fallback_reason(), None);
    let oracle = MupdfEngine::new(1);
    let (doc, _) = oracle.open(&path, None).map_err(|e| format!("{e:?}"))?;
    let mut gpu = GpuRenderer::new()?;
    for scale in [0.25f32, 1.0] {
        let started = Instant::now();
        let cpu = render_scene(
            &scene,
            &SceneOptions {
                scale: f64::from(scale),
                ..SceneOptions::default()
            },
        );
        let cpu_ms = started.elapsed().as_secs_f64() * 1000.0;
        let started = Instant::now();
        let image = gpu.render_page(&scene, f64::from(scale))?;
        let gpu_ms = started.elapsed().as_secs_f64() * 1000.0;
        let pixels = gpu.read_pixels(&image)?;
        let reference = oracle
            .render(
                doc,
                RenderRequest {
                    page: 0,
                    scale,
                    rotation: 0,
                    tile: None,
                    generation: 0,
                },
            )?
            .ok_or("no oracle pixels")?;
        assert_eq!(image.width, reference.width);
        assert!(reference.height >= image.height && reference.height - image.height <= 1);
        if reference.height != image.height {
            println!(
                "oracle extent {}x{}; native {}x{}; comparing common rows (ceil vs round)",
                reference.width, reference.height, image.width, image.height
            );
        }
        let mut rgba = reference.bgra;
        rgba.truncate((image.width * image.height * 4) as usize);
        for p in rgba.chunks_exact_mut(4) {
            p.swap(0, 2);
        }
        let region = (scale == 1.0).then_some((450, 3610, 1050, 170));
        println!(
            "scale={scale} size={}x{} cpu_ms={cpu_ms:.3} gpu_ms={gpu_ms:.3} cpu_oracle={:?} gpu_oracle={:?} gpu_cpu={:?} imprint_cpu={:?} imprint_gpu={:?}",
            image.width,
            image.height,
            metrics(cpu.data_as_u8_slice(), &rgba, image.width, None),
            metrics(&pixels, &rgba, image.width, None),
            metrics(&pixels, cpu.data_as_u8_slice(), image.width, None),
            metrics(cpu.data_as_u8_slice(), &rgba, image.width, region),
            metrics(&pixels, &rgba, image.width, region)
        );
        for (name, data) in [
            ("cpu", cpu.data_as_u8_slice()),
            ("gpu", pixels.as_slice()),
            ("mupdf", rgba.as_slice()),
        ] {
            image::save_buffer(
                out.join(format!("{name}-{scale}.png")),
                data,
                image.width,
                image.height,
                image::ExtendedColorType::Rgba8,
            )?;
        }
        let tile = if scale == 1.0 {
            TilePx {
                x: 450,
                y: 3590,
                w: 512,
                h: 256,
            }
        } else {
            TilePx {
                x: 110,
                y: 880,
                w: 256,
                h: 100,
            }
        };
        let tile_image = gpu.render_tile(
            &scene,
            f64::from(scale),
            (tile.x, tile.y),
            (tile.w, tile.h),
            None,
        )?;
        let tile_pixels = gpu.read_pixels(&tile_image)?;
        let mut max = 0;
        for y in 0..tile.h {
            for x in 0..tile.w {
                let t = ((y * tile.w + x) * 4) as usize;
                let p = (((y + tile.y) * image.width + x + tile.x) * 4) as usize;
                for c in 0..4 {
                    max = max.max(tile_pixels[t + c].abs_diff(pixels[p + c]));
                }
            }
        }
        println!("GPU whole/tile max={max}");
        assert!(max <= 1, "GPU tile must retain fine mask sampling");
        gpu.release_textures();
    }
    oracle.close(doc);
    Ok(())
}
