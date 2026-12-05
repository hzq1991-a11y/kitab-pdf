//! Compare one page between the hayro engine and MuPDF: text and pixels.
//!
//! ```text
//! cargo run --release -p kitab-engine-pdf --example mupdf_compare -- <file.pdf> [page...]
//! ```

use kitab_core::RenderRequest;
use kitab_engine_mupdf::MupdfEngine;
use kitab_engine_pdf::PdfSceneEngine;
use kitab_ui::engine::DocEngine;
use std::path::PathBuf;

fn request(page: u32) -> RenderRequest {
    RenderRequest {
        page,
        scale: 1.0,
        rotation: 0,
        tile: None,
        generation: 0,
    }
}

fn main() -> Result<(), String> {
    let mut args = std::env::args().skip(1);
    let path = PathBuf::from(
        args.next()
            .ok_or("usage: mupdf_compare <file.pdf> [page...]")?,
    );
    let pages: Vec<u32> = args
        .map(|p| p.parse::<u32>())
        .collect::<Result<_, _>>()
        .map_err(|e| e.to_string())?;

    let ours = PdfSceneEngine::new();
    let mupdf = MupdfEngine::new(1);
    let (us, info) = ours
        .open(&path, None)
        .map_err(|e| format!("hayro open: {e:?}"))?;
    let (theirs, _) = mupdf
        .open(&path, None)
        .map_err(|e| format!("mupdf open: {e:?}"))?;
    let list: Vec<u32> = if pages.is_empty() {
        (0..info.page_count).collect()
    } else {
        pages
    };

    for page in list {
        let a = ours.render(us, request(page))?.ok_or("ours: no bitmap")?;
        let b = mupdf
            .render(theirs, request(page))?
            .ok_or("mupdf: no bitmap")?;
        let (w, h) = (a.width.min(b.width), a.height.min(b.height));
        let mut sum = 0u64;
        let mut max = 0i32;
        let mut over32 = 0u64;
        let mut ink_a = 0u64;
        let mut ink_b = 0u64;
        let bands = 8usize;
        let mut band_over32 = vec![0u64; bands];
        let mut band_total = vec![0u64; bands];
        let mut band_ink_a = vec![0u64; bands];
        let mut band_ink_b = vec![0u64; bands];
        let mut band_ours_only = vec![0u64; bands];
        let mut band_mupdf_only = vec![0u64; bands];
        for y in 0..h {
            let band = (y as usize * bands / h as usize).min(bands - 1);
            for x in 0..w {
                let ia = ((y * a.width + x) * 4) as usize;
                let ib = ((y * b.width + x) * 4) as usize;
                let dark_a = a.bgra[ia] < 128 && a.bgra[ia + 1] < 128 && a.bgra[ia + 2] < 128;
                let dark_b = b.bgra[ib] < 128 && b.bgra[ib + 1] < 128 && b.bgra[ib + 2] < 128;
                match (dark_a, dark_b) {
                    (true, false) => band_ours_only[band] += 1,
                    (false, true) => band_mupdf_only[band] += 1,
                    _ => {}
                }
                for c in 0..3 {
                    let d = (a.bgra[ia + c] as i32 - b.bgra[ib + c] as i32).abs();
                    sum += d as u64;
                    max = max.max(d);
                    if d > 32 {
                        over32 += 1;
                        band_over32[band] += 1;
                    }
                    band_total[band] += 1;
                    if a.bgra[ia + c] < 128 {
                        ink_a += 1;
                        band_ink_a[band] += 1;
                    }
                    if b.bgra[ib + c] < 128 {
                        ink_b += 1;
                        band_ink_b[band] += 1;
                    }
                }
            }
        }
        let n = (w as u64 * h as u64 * 3) as f64;
        println!(
            "p{}: size {}x{} vs {}x{}, mean={:.3} max={} over32={:.3}% ink ours={:.3}% mupdf={:.3}%",
            page + 1,
            a.width,
            a.height,
            b.width,
            b.height,
            sum as f64 / n,
            max,
            over32 as f64 / n * 100.0,
            ink_a as f64 / n * 100.0,
            ink_b as f64 / n * 100.0
        );
        let band = (0..bands)
            .map(|i| {
                format!(
                    "{:.1}/{:.1}/{:.1}",
                    band_over32[i] as f64 / band_total[i] as f64 * 100.0,
                    band_ink_a[i] as f64 / band_total[i] as f64 * 100.0,
                    band_ink_b[i] as f64 / band_total[i] as f64 * 100.0
                )
            })
            .collect::<Vec<_>>()
            .join(" ");
        println!("  bands (over32%/ink ours/mupdf top->bottom): {band}");
        let bands2 = (0..bands)
            .map(|i| {
                format!(
                    "{:.1}/{:.1}",
                    band_ours_only[i] as f64 / band_total[i] as f64 * 100.0,
                    band_mupdf_only[i] as f64 / band_total[i] as f64 * 100.0
                )
            })
            .collect::<Vec<_>>()
            .join(" ");
        println!("  ours-only/mupdf-only dark bands (top->bottom): {bands2}");
        if let Some(dir) = std::env::var_os("KITAB_COMPARE_DUMP") {
            let dir = std::path::PathBuf::from(dir);
            let _ = std::fs::create_dir_all(&dir);
            let _ = write_bmp(&dir.join(format!("p{}-ours.bmp", page + 1)), &a);
            let _ = write_bmp(&dir.join(format!("p{}-mupdf.bmp", page + 1)), &b);
        }
        let ours_text = ours.page_text(us, page).unwrap_or_default();
        let mupdf_text = mupdf.page_text(theirs, page).unwrap_or_default();
        if ours_text != mupdf_text {
            let take = |text: &str| -> String { text.chars().take(120).collect() };
            println!("  ours text:  {:?}", take(&ours_text));
            println!("  mupdf text: {:?}", take(&mupdf_text));
        }
    }
    ours.close(us);
    mupdf.close(theirs);
    Ok(())
}

/// Write a BGRA bitmap as a 24-bit bottom-up BMP, so a Python script can diff it.
fn write_bmp(path: &std::path::Path, bitmap: &kitab_core::Bitmap) -> std::io::Result<()> {
    let width = bitmap.width;
    let height = bitmap.height;
    let row = (width * 3 + 3) & !3;
    let file_size = 54 + row * height;
    let mut out = Vec::with_capacity(file_size as usize);
    out.extend_from_slice(b"BM");
    out.extend_from_slice(&file_size.to_le_bytes());
    out.extend_from_slice(&[0u8; 4]);
    out.extend_from_slice(&54u32.to_le_bytes());
    out.extend_from_slice(&40u32.to_le_bytes());
    out.extend_from_slice(&(width as i32).to_le_bytes());
    out.extend_from_slice(&(height as i32).to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&24u16.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&(row * height).to_le_bytes());
    out.extend_from_slice(&[0u8; 16]);
    for y in (0..height).rev() {
        let mut line = Vec::with_capacity(row as usize);
        for x in 0..width {
            let i = ((y * width + x) * 4) as usize;
            line.extend_from_slice(&[bitmap.bgra[i], bitmap.bgra[i + 1], bitmap.bgra[i + 2]]);
        }
        line.resize(row as usize, 0);
        out.extend_from_slice(&line);
    }
    std::fs::write(path, out)
}
