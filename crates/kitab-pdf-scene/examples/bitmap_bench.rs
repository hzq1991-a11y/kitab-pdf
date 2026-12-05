//! Time `PageScene::compile` for one page and hash the raster payloads, so the serial and
//! row-parallel bitmap paths can be compared exactly.
//!
//! ```text
//! cargo run --release -p kitab-pdf-scene --example bitmap_bench -- <file.pdf> <page> [repeats]
//! KITAB_PDF_BITMAP_THREADS=1|4 ...
//! ```
//!
//! The hash covers every `Item::Image` width/height/RGBA payload in paint order (including the
//! images that stencil masks are expanded into), so equal hashes mean the two paths produced
//! identical pixels.

use kitab_pdf_scene::{Item, PageScene, hayro_syntax::Pdf};
use std::time::{Duration, Instant};

const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;

fn fnv1a(mut hash: u64, bytes: &[u8]) -> u64 {
    for &byte in bytes {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(FNV_PRIME);
    }
    hash
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args().skip(1);
    let path = args
        .next()
        .ok_or("usage: bitmap_bench <file.pdf> <page> [repeats]")?;
    let page: usize = args
        .next()
        .ok_or("usage: bitmap_bench <file.pdf> <page> [repeats]")?
        .parse()?;
    let repeats: usize = args.next().map_or(Ok(7), |value| value.parse())?;

    let pdf = Pdf::new(std::fs::read(&path)?)
        .map_err(|error| format!("failed to load {path}: {error:?}"))?;
    let threads = std::env::var("KITAB_PDF_BITMAP_THREADS").unwrap_or_else(|_| "auto".to_string());

    let mut times = Vec::with_capacity(repeats);
    let mut items = 0usize;
    let mut images = 0usize;
    let mut image_bytes = 0usize;
    let mut hash = FNV_OFFSET;

    for _ in 0..repeats {
        let started = Instant::now();
        let scene = PageScene::compile(&pdf, page)?;
        times.push(started.elapsed());
        items = scene.items.len();
        images = 0;
        image_bytes = 0;
        hash = FNV_OFFSET;
        for item in &scene.items {
            if let Item::Image {
                width,
                height,
                rgba,
                ..
            } = item
            {
                images += 1;
                image_bytes += rgba.len();
                hash = fnv1a(hash, &width.to_le_bytes());
                hash = fnv1a(hash, &height.to_le_bytes());
                hash = fnv1a(hash, rgba);
            }
        }
    }

    times.sort_unstable();
    let median: Duration = times[times.len() / 2];
    println!(
        "page={page} threads={threads} items={items} images={images} image_bytes={image_bytes} \
         hash={hash:016x} median={:.2?}",
        median
    );
    Ok(())
}
