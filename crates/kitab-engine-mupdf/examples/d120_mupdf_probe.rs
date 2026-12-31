//! MuPDF fallback render probe used for D120 zoom investigations.
//!
//! Usage:
//!   d120_mupdf_probe <pdf> whole <scale> <out.ppm>
//!   d120_mupdf_probe <pdf> tiles <scale> <out.ppm> [tile-size]
//!   d120_mupdf_probe <pdf> tile <scale> <out.ppm> <x> <y> <w> <h>

use kitab_core::{RenderRequest, TilePx};
use kitab_engine_mupdf::MupdfEngine;
use kitab_ui::engine::DocEngine;
use std::io::Write;
use std::time::Instant;

fn stats(bgra: &[u8], w: u32, h: u32) -> (f64, f64, f64, u8, u8) {
    let mut sum = 0.0f64;
    let mut dark = 0u64;
    let mut white = 0u64;
    let mut min = 255u8;
    let mut max = 0u8;
    let n = (w as usize).saturating_mul(h as usize);
    for px in bgra.chunks_exact(4).take(n) {
        let luma = 0.114 * px[0] as f64 + 0.587 * px[1] as f64 + 0.299 * px[2] as f64;
        sum += luma;
        if luma < 128.0 {
            dark += 1;
        }
        if luma > 250.0 {
            white += 1;
        }
        let p = px[1];
        min = min.min(p);
        max = max.max(p);
    }
    (
        sum / n.max(1) as f64,
        dark as f64 / n.max(1) as f64,
        white as f64 / n.max(1) as f64,
        min,
        max,
    )
}

fn save_ppm(path: &str, rgb: &[u8], w: u32, h: u32) -> Result<(), String> {
    let mut f = std::fs::File::create(path).map_err(|e| format!("create {path}: {e}"))?;
    write!(f, "P6\n{w} {h}\n255\n").map_err(|e| e.to_string())?;
    f.write_all(rgb).map_err(|e| e.to_string())
}

fn main() -> Result<(), String> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.len() < 4 {
        return Err("usage: d120_mupdf_probe <pdf> <whole|tiles|tile> <scale> <out.ppm> [tile args]".into());
    }
    let path = &args[0];
    let mode = &args[1];
    let scale: f32 = args[2].parse().map_err(|e| format!("scale: {e}"))?;
    let out = &args[3];
    let engine = MupdfEngine::new(1);
    let (handle, info) = engine
        .open(std::path::Path::new(path), None)
        .map_err(|e| format!("open: {e:?}"))?;
    let size = info.page_sizes[0];
    let full_w = (size.w * scale).ceil() as u32;
    let full_h = (size.h * scale).ceil() as u32;
    println!(
        "file={path} page=0 size={:.2}x{:.2} full={full_w}x{full_h} scale={scale:.4} mode={mode}",
        size.w, size.h
    );
    let made = |tile: Option<TilePx>, generation: u64| RenderRequest {
        page: 0,
        scale,
        rotation: 0,
        tile,
        generation,
    };
    match mode.as_str() {
        "whole" => {
            let t = Instant::now();
            let bmp = engine
                .render(handle, made(None, 0))
                .map_err(|e| format!("render: {e}"))?
                .ok_or("no bitmap")?;
            let (mean, dark, white, min, max) = stats(&bmp.bgra, bmp.width, bmp.height);
            println!(
                "whole {}x{} ms={:.1} mean={mean:.2} dark={dark:.4} white={white:.4} min={min} max={max}",
                bmp.width,
                bmp.height,
                t.elapsed().as_secs_f64() * 1000.0
            );
            let mut rgb = Vec::with_capacity(bmp.bgra.len() / 4 * 3);
            for px in bmp.bgra.chunks_exact(4) {
                rgb.extend_from_slice(&[px[2], px[1], px[0]]);
            }
            save_ppm(out, &rgb, bmp.width, bmp.height)?;
        }
        "tile" => {
            let nums: Vec<u32> = args[4..]
                .iter()
                .map(|s| s.parse().map_err(|e| format!("tile arg: {e}")))
                .collect::<Result<_, _>>()?;
            if nums.len() != 4 {
                return Err("tile needs x y w h".into());
            }
            let tile = TilePx { x: nums[0], y: nums[1], w: nums[2], h: nums[3] };
            let t = Instant::now();
            let bmp = engine
                .render(handle, made(Some(tile), 0))
                .map_err(|e| format!("render: {e}"))?
                .ok_or("no bitmap")?;
            let (mean, dark, white, min, max) = stats(&bmp.bgra, bmp.width, bmp.height);
            println!(
                "tile {},{},{}x{} -> {}x{} ms={:.1} mean={mean:.2} dark={dark:.4} white={white:.4} min={min} max={max}",
                tile.x,
                tile.y,
                tile.w,
                tile.h,
                bmp.width,
                bmp.height,
                t.elapsed().as_secs_f64() * 1000.0
            );
            let mut rgb = Vec::with_capacity(bmp.bgra.len() / 4 * 3);
            for px in bmp.bgra.chunks_exact(4) {
                rgb.extend_from_slice(&[px[2], px[1], px[0]]);
            }
            save_ppm(out, &rgb, bmp.width, bmp.height)?;
        }
        "tiles" => {
            let tile_size: u32 = args.get(4).and_then(|s| s.parse().ok()).unwrap_or(512);
            let mut rgb = vec![255u8; full_w as usize * full_h as usize * 3];
            let mut count = 0usize;
            let mut errors = 0usize;
            let mut y = 0u32;
            let started = Instant::now();
            while y < full_h {
                let mut x = 0u32;
                while x < full_w {
                    let w = tile_size.min(full_w - x);
                    let h = tile_size.min(full_h - y);
                    let tile = TilePx { x, y, w, h };
                    match engine.render(handle, made(Some(tile), 0)) {
                        Ok(Some(bmp)) => {
                            if bmp.width != w || bmp.height != h {
                                println!("tile {x},{y} {w}x{h} returned {}x{}", bmp.width, bmp.height);
                            }
                            for row in 0..h.min(bmp.height) {
                                for col in 0..w.min(bmp.width) {
                                    let si = ((row * bmp.width + col) * 4) as usize;
                                    let di =
                                        ((y + row) as usize * full_w as usize + (x + col) as usize) * 3;
                                    rgb[di] = bmp.bgra[si + 2];
                                    rgb[di + 1] = bmp.bgra[si + 1];
                                    rgb[di + 2] = bmp.bgra[si];
                                }
                            }
                            count += 1;
                        }
                        Ok(None) => {
                            errors += 1;
                            println!("tile {x},{y} {w}x{h} NONE");
                        }
                        Err(e) => {
                            errors += 1;
                            println!("tile {x},{y} {w}x{h} ERROR {e}");
                        }
                    }
                    x += tile_size;
                }
                y += tile_size;
            }
            let mut bgra = vec![0u8; full_w as usize * full_h as usize * 4];
            for (i, px) in rgb.chunks_exact(3).enumerate() {
                bgra[i * 4] = px[2];
                bgra[i * 4 + 1] = px[1];
                bgra[i * 4 + 2] = px[0];
                bgra[i * 4 + 3] = 255;
            }
            let (mean, dark, white, min, max) = stats(&bgra, full_w, full_h);
            println!(
                "tiles {}x{} tile_size={tile_size} count={count} errors={errors} ms={:.1} mean={mean:.2} dark={dark:.4} white={white:.4} min={min} max={max}",
                full_w,
                full_h,
                started.elapsed().as_secs_f64() * 1000.0
            );
            save_ppm(out, &rgb, full_w, full_h)?;
        }
        _ => return Err(format!("unknown mode {mode}")),
    }
    engine.close(handle);
    Ok(())
}
