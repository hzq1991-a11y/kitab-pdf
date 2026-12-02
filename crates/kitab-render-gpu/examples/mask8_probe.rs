//! Would an 8-bit coverage page replace the RGBA page losslessly?
//!
//! Renders a page on the CPU, checks whether every paint is grey (no images, no
//! gradients, all solid colours near-grey), then turns the rendered pixels into a
//! single coverage byte per pixel plus an ink/paper pair, composites it back and
//! compares with the original. That is exactly what a "text page as R8" GPU path
//! would do, so the numbers decide whether it is worth building.
//!
//! ```text
//! cargo run --release -p kitab-render-gpu --example mask8_probe -- <file.pdf> [scale] [pages]
//! ```

use std::path::PathBuf;

use kitab_pdf_scene::{Item, PageScene, Paint, device::compile_page, hayro_syntax::Pdf};
use kitab_render_cpu::native::{SceneOptions, render_scene};

/// Is every paint a grey solid colour, with no image or gradient anywhere?
fn monochrome(page: &PageScene) -> Option<f32> {
    let mut darkest = 1.0f32;
    let mut any = false;
    for item in &page.items {
        let paint = match item {
            Item::Fill { paint, .. } | Item::Stroke { paint, .. } | Item::Glyph { paint, .. } => {
                paint
            }
            Item::Image { .. } => return None,
            // A mask draws its own items, which are checked on their own.
            Item::PushMask(mask) => {
                if monochrome(&PageScene {
                    width: page.width,
                    height: page.height,
                    items: mask.items.clone(),
                })
                .is_none()
                {
                    return None;
                }
                continue;
            }
            _ => continue,
        };
        match paint {
            Paint::Solid(color) => {
                let [r, g, b, _] = color.rgba;
                let spread = r.max(g).max(b) - r.min(g).min(b);
                if spread > 0.02 {
                    return None;
                }
                let luma = 0.2126 * r + 0.7152 * g + 0.0722 * b;
                darkest = darkest.min(luma);
                any = true;
            }
            _ => return None,
        }
    }
    any.then_some(darkest)
}

fn main() -> anyhow::Result<()> {
    let mut arguments = std::env::args().skip(1);
    let path = PathBuf::from(
        arguments
            .next()
            .ok_or_else(|| anyhow::anyhow!("usage: mask8_probe <file.pdf> [scale] [pages]"))?,
    );
    let scale: f64 = arguments
        .next()
        .map(|a| a.parse())
        .transpose()?
        .unwrap_or(1.5);
    let pages: Option<usize> = arguments.next().map(|a| a.parse()).transpose()?;

    let bytes = std::fs::read(&path)?;
    let pdf = Pdf::new(bytes).map_err(|error| anyhow::anyhow!("{error:?}"))?;
    let count = pdf.pages().len();
    let pages = pages.unwrap_or(count).min(count);
    println!("{}: {count} pages, scale {scale}", path.display());

    let mut grey_pages = 0usize;
    for index in 0..pages {
        let (page, _skipped) = match compile_page(&pdf, index) {
            Ok(compiled) => compiled,
            Err(error) => {
                println!("page {}: compile failed: {error:?}", index + 1);
                continue;
            }
        };
        let ink = match monochrome(&page) {
            Some(ink) => ink,
            None => {
                println!(
                    "page {}: colour ({} items) — stays RGBA",
                    index + 1,
                    page.items.len()
                );
                continue;
            }
        };
        grey_pages += 1;

        let options = SceneOptions {
            scale,
            white_background: true,
        };
        let pixmap = render_scene(&page, &options);
        let data = pixmap.data_as_u8_slice();
        // The CPU pixmap is premultiplied BGRA; the background is white.
        let mut mask = Vec::with_capacity(data.len() / 4);
        let mut paper = 0.0f64;
        for pixel in data.chunks_exact(4) {
            let b = f32::from(pixel[0]);
            let g = f32::from(pixel[1]);
            let r = f32::from(pixel[2]);
            let luma = 0.2126 * f64::from(r) + 0.7152 * f64::from(g) + 0.0722 * f64::from(b);
            paper = paper.max(luma);
            mask.push(luma);
        }
        // coverage = (paper - luma) / (paper - ink), quantised to a byte.
        let ink_byte = f64::from(ink) * 255.0;
        let mut worst = 0u8;
        let mut sum = 0f64;
        let mut over2 = 0usize;
        for (index, pixel) in data.chunks_exact(4).enumerate() {
            let luma = mask[index];
            let coverage = if paper > ink_byte {
                ((paper - luma) / (paper - ink_byte)).clamp(0.0, 1.0)
            } else {
                0.0
            };
            let byte = (coverage * 255.0).round() as u8;
            let back = paper - f64::from(byte) / 255.0 * (paper - ink_byte);
            for channel in 0..3 {
                let original = match channel {
                    0 => f64::from(pixel[0]),
                    1 => f64::from(pixel[1]),
                    _ => f64::from(pixel[2]),
                };
                let delta = (original - back).abs();
                sum += delta;
                if delta > 2.0 {
                    over2 += 1;
                }
                worst = worst.max(delta.round() as u8);
            }
        }
        let pixels = data.len() / 4;
        println!(
            "page {}: grey (ink {ink:.2}, paper {paper:.0}), {} items; {}x{} px; reconstruct mean {:.3}, over2 {:.3}%, max {worst}; VRAM {} -> {} KB",
            index + 1,
            page.items.len(),
            pixmap.width(),
            pixmap.height(),
            sum / (pixels as f64 * 3.0),
            over2 as f64 / (pixels as f64 * 3.0) * 100.0,
            pixels * 4 / 1024,
            pixels / 1024,
        );
    }
    println!("grey pages: {grey_pages}/{pages}");
    Ok(())
}
