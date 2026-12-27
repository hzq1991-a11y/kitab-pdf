//! R5 rotation correctness probe: GPU root affine against an independently
//! rotated unrotated GPU raster and the CPU rotation oracle, including tiles.
use anyhow::{Context as _, Result};
use kitab_pdf_scene::{device::compile_page, hayro_syntax::Pdf};
use kitab_render_cpu::native::{SceneOptions, render_with_transform};
use kitab_render_gpu::GpuRenderer;
use std::path::PathBuf;
use vello::kurbo::Affine;

fn rotate(width: f64, height: f64, degrees: u16) -> Affine {
    match degrees % 360 {
        90 => Affine::new([0.0, 1.0, -1.0, 0.0, height, 0.0]),
        180 => Affine::new([-1.0, 0.0, 0.0, -1.0, width, height]),
        270 => Affine::new([0.0, -1.0, 1.0, 0.0, 0.0, width]),
        _ => Affine::IDENTITY,
    }
}

#[derive(Default)]
struct Delta {
    channels: usize,
    max: u8,
    pixels: usize,
    over8: usize,
    sum: u64,
}

fn delta(a: &[u8], b: &[u8]) -> Delta {
    assert_eq!(a.len(), b.len());
    let mut d = Delta::default();
    for (pa, pb) in a.chunks_exact(4).zip(b.chunks_exact(4)) {
        let mut pixel = false;
        let mut over = false;
        for (&x, &y) in pa.iter().zip(pb) {
            let diff = x.abs_diff(y);
            d.channels += usize::from(diff != 0);
            d.max = d.max.max(diff);
            d.sum += u64::from(diff);
            pixel |= diff != 0;
            over |= diff > 8;
        }
        d.pixels += usize::from(pixel);
        d.over8 += usize::from(over);
    }
    d
}

fn line(label: &str, d: &Delta, pixels: usize) -> String {
    format!(
        "{label}: changed_channels={} max={} pixels_changed={}/{} pixels_over8={} mean_abs={:.6}",
        d.channels,
        d.max,
        d.pixels,
        pixels,
        d.over8,
        d.sum as f64 / (pixels * 4).max(1) as f64
    )
}

/// Reorient an unrotated RGBA raster independently of vello's root transform.
fn rearrange(src: &[u8], width: usize, height: usize, degrees: u16) -> Vec<u8> {
    let (dw, dh) = if matches!(degrees % 360, 90 | 270) {
        (height, width)
    } else {
        (width, height)
    };
    let mut out = vec![0u8; dw * dh * 4];
    for dy in 0..dh {
        for dx in 0..dw {
            let (sx, sy) = match degrees % 360 {
                90 => (dy, height - 1 - dx),
                180 => (width - 1 - dx, height - 1 - dy),
                270 => (width - 1 - dy, dx),
                _ => (dx, dy),
            };
            let s = (sy * width + sx) * 4;
            let d = (dy * dw + dx) * 4;
            out[d..d + 4].copy_from_slice(&src[s..s + 4]);
        }
    }
    out
}

fn main() -> Result<()> {
    let mut args = std::env::args().skip(1);
    let input = PathBuf::from(args.next().context("PDF path")?);
    let page_index: usize = args
        .next()
        .context("1-based page")?
        .parse::<usize>()?
        .checked_sub(1)
        .context("page must be positive")?;
    let scale: f64 = args
        .next()
        .unwrap_or_else(|| "1.37".to_string())
        .parse()
        .context("scale")?;
    let pdf = Pdf::new(std::fs::read(&input)?).map_err(|e| anyhow::anyhow!("{e:?}"))?;
    let (page, skipped) = compile_page(&pdf, page_index).map_err(|e| anyhow::anyhow!("{e:?}"))?;
    println!(
        "R5 rotation probe: {} page {} scale={} items={} skipped={}",
        input.display(),
        page_index + 1,
        scale,
        page.items.len(),
        skipped
    );
    let mut renderer = GpuRenderer::new()?;
    println!("adapter={}", renderer.adapter().name);
    let bounds = page.item_bounds();
    let plain = renderer.render_page_with_rotation_check_payloads(
        &page,
        scale,
        0,
        Some(&bounds),
        &|| true,
        None,
    )?;
    let plain_pixels = renderer.read_pixels(&plain)?;
    let pw = plain.width as usize;
    let ph = plain.height as usize;
    assert_eq!(plain_pixels.len(), pw * ph * 4);
    let cpu_options = SceneOptions {
        scale,
        white_background: true,
    };
    let cpu_plain = render_with_transform(
        &page,
        &cpu_options,
        pw as u16,
        ph as u16,
        Affine::scale(scale),
    );
    println!(
        "{}",
        line(
            "rotation=0 GPU-vs-CPU",
            &delta(&plain_pixels, cpu_plain.data_as_u8_slice()),
            pw * ph
        )
    );
    for degrees in [90u16, 180, 270] {
        let started = std::time::Instant::now();
        let gpu = match renderer.render_page_with_rotation_check_payloads(
            &page,
            scale,
            degrees,
            Some(&bounds),
            &|| true,
            None,
        ) {
            Ok(image) => image,
            Err(error) => {
                println!(
                    "rotation={degrees}: GPU refused ({error:#}); caller must use CPU fallback"
                );
                continue;
            }
        };
        let gpu_ms = started.elapsed().as_secs_f64() * 1000.0;
        let pixels = renderer.read_pixels(&gpu)?;
        let (width, height) = (gpu.width as usize, gpu.height as usize);
        let expected = if matches!(degrees, 90 | 270) {
            (ph, pw)
        } else {
            (pw, ph)
        };
        assert_eq!((width, height), expected, "rotated dimensions");
        let reversed = rearrange(&plain_pixels, pw, ph, degrees);
        println!(
            "{}",
            line(
                &format!("rotation={degrees} GPU-rotated-vs-rearranged-GPU"),
                &delta(&pixels, &reversed),
                width * height
            )
        );
        let started = std::time::Instant::now();
        let cpu = render_with_transform(
            &page,
            &cpu_options,
            width as u16,
            height as u16,
            Affine::scale(scale) * rotate(f64::from(page.width), f64::from(page.height), degrees),
        );
        let cpu_ms = started.elapsed().as_secs_f64() * 1000.0;
        println!(
            "{} gpu_ms={gpu_ms:.3} cpu_ms={cpu_ms:.3}",
            line(
                &format!("rotation={degrees} GPU-rotated-vs-CPU-rotated"),
                &delta(&pixels, cpu.data_as_u8_slice()),
                width * height
            )
        );
        let mut tile_results = Vec::new();
        for (tx, ty) in [
            (0u32, 0u32),
            (256, 192),
            (512, 0),
            (width as u32 / 2, height as u32 / 2),
        ] {
            let tw = 192u32.min(width as u32).max(1);
            let th = 160u32.min(height as u32).max(1);
            if tx + tw > width as u32 || ty + th > height as u32 {
                continue;
            }
            let image = match renderer.render_tile_with_rotation_check_payloads(
                &page,
                scale,
                degrees,
                (tx, ty),
                (tw, th),
                Some(&bounds),
                &|| true,
                None,
            ) {
                Ok(image) => image,
                Err(error) => {
                    tile_results.push(format!("({tx},{ty}) refused {error:#}"));
                    continue;
                }
            };
            assert_eq!((image.width, image.height), (tw, th));
            let tile = renderer.read_pixels(&image)?;
            let mut crop = Vec::with_capacity(tile.len());
            for y in ty..ty + th {
                let offset = ((y as usize * width) + tx as usize) * 4;
                crop.extend_from_slice(&pixels[offset..offset + tw as usize * 4]);
            }
            let d = delta(&tile, &crop);
            tile_results.push(format!(
                "({tx},{ty},{tw},{th}) channels={} max={} over8={}",
                d.channels, d.max, d.over8
            ));
        }
        println!("rotation={degrees} tiles: {}", tile_results.join(" | "));
    }
    Ok(())
}
