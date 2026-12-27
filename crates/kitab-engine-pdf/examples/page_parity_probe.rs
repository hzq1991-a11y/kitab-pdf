//! Compare the native scene renderer with MuPDF on one page, pixel by pixel.
//! Used to validate routing changes: a page that stops falling back must still
//! paint what the fallback painted, including deep-zoom tiles.
//!
//! ```text
//! cargo run --release -p kitab-engine-pdf --example page_parity_probe -- <file.pdf> <page0> <scale> <out-dir> [tile x,y]
//! ```

use std::path::{Path, PathBuf};

use kitab_core::{Bitmap, RenderRequest, TilePx};
use kitab_engine_mupdf::MupdfEngine;
use kitab_engine_pdf::PdfSceneEngine;
use kitab_ui::engine::DocEngine;

struct Difference {
    mean: f64,
    max: u8,
    over_2: usize,
    over_8: usize,
    pixels: usize,
    width: u32,
    height: u32,
    stable_pixels: usize,
    stable_bad: usize,
    stable_max: u8,
}

/// Compare the common top-left area. The scene renderer and MuPDF can round a
/// page's device bounds one pixel apart; the last row/column is outside that
/// common area and is reported separately rather than treated as a mismatch.
fn difference(actual: &Bitmap, expected: &Bitmap) -> Result<Difference, String> {
    let width = actual.width.min(expected.width);
    let height = actual.height.min(expected.height);
    if actual.width.abs_diff(expected.width) > 1 || actual.height.abs_diff(expected.height) > 1 {
        return Err(format!(
            "size differs: {}x{} vs {}x{}",
            actual.width, actual.height, expected.width, expected.height
        ));
    }
    let mut total = 0u64;
    let mut max = 0;
    let mut over_2 = 0usize;
    let mut over_8 = 0usize;
    for y in 0..height as usize {
        for x in 0..width as usize {
            let a = (y * actual.width as usize + x) * 4;
            let b = (y * expected.width as usize + x) * 4;
            for channel in 0..4 {
                let delta = actual.bgra[a + channel].abs_diff(expected.bgra[b + channel]);
                total += u64::from(delta);
                max = max.max(delta);
                over_2 += usize::from(delta > 2);
                over_8 += usize::from(delta > 8);
            }
        }
    }
    let pixels = width as usize * height as usize * 4;
    // Eroded witness: a 5x5 neighbourhood in the oracle that is uniform to
    // within one level is either solid ink or solid background. Content that
    // is structurally different moves those pixels; AA edges alone do not.
    let mut stable_pixels = 0usize;
    let mut stable_bad = 0usize;
    let mut stable_max = 0u8;
    if width > 4 && height > 4 {
        for y in 2..height as usize - 2 {
            for x in 2..width as usize - 2 {
                let a = (y * actual.width as usize + x) * 4;
                let b = (y * expected.width as usize + x) * 4;
                let stable = (y - 2..=y + 2).all(|yy| {
                    (x - 2..=x + 2).all(|xx| {
                        let nearby = (yy * expected.width as usize + xx) * 4;
                        (0..4).all(|channel| {
                            expected.bgra[nearby + channel].abs_diff(expected.bgra[b + channel])
                                <= 1
                        })
                    })
                });
                if stable {
                    stable_pixels += 1;
                    let delta = (0..4)
                        .map(|channel| {
                            actual.bgra[a + channel].abs_diff(expected.bgra[b + channel])
                        })
                        .max()
                        .unwrap();
                    stable_max = stable_max.max(delta);
                    stable_bad += usize::from(delta > 5);
                }
            }
        }
    }
    Ok(Difference {
        mean: total as f64 / pixels as f64,
        max,
        over_2,
        over_8,
        pixels,
        width,
        height,
        stable_pixels,
        stable_bad,
        stable_max,
    })
}

fn save_png(path: &Path, bitmap: &Bitmap) -> Result<(), Box<dyn std::error::Error>> {
    let mut rgba = bitmap.bgra.clone();
    for pixel in rgba.chunks_exact_mut(4) {
        pixel.swap(0, 2);
    }
    image::save_buffer(
        path,
        &rgba,
        bitmap.width,
        bitmap.height,
        image::ExtendedColorType::Rgba8,
    )?;
    Ok(())
}

/// Render the 5x5 tile grid a deep-zoom viewport would ask for on one page.
/// The first tile includes whatever one-time page setup the engine needs.
fn render_grid<E: DocEngine>(
    engine: &E,
    doc: u64,
    page: u32,
    scale: f32,
) -> Result<(f64, f64, Vec<Bitmap>), String> {
    let mut first = 0.0;
    let mut total = 0.0;
    let mut tiles = Vec::new();
    for row in 0..5u32 {
        for col in 0..5u32 {
            let request = RenderRequest {
                page,
                scale,
                rotation: 0,
                tile: Some(TilePx {
                    x: col * 512,
                    y: row * 512,
                    w: 512,
                    h: 512,
                }),
                generation: 0,
            };
            let started = std::time::Instant::now();
            let bitmap = engine
                .render(doc, request)
                .map_err(|error| format!("tile {col},{row}: {error}"))?
                .ok_or_else(|| format!("tile {col},{row}: nothing"))?;
            let elapsed = started.elapsed().as_secs_f64() * 1000.0;
            if row == 0 && col == 0 {
                first = elapsed;
            }
            total += elapsed;
            tiles.push(bitmap);
        }
    }
    Ok((first, total, tiles))
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args = std::env::args().skip(1).collect::<Vec<_>>();
    if args.len() < 4 {
        return Err(
            "usage: page_parity_probe <file.pdf> <page0> <scale> <out-dir> [tile x,y | grid]"
                .into(),
        );
    }
    let book = PathBuf::from(&args[0]);
    let page: u32 = args[1].parse()?;
    let scale: f32 = args[2].parse()?;
    let out = PathBuf::from(&args[3]);
    std::fs::create_dir_all(&out)?;
    let grid = args.get(4).is_some_and(|value| value == "grid");
    let tile = args.get(4).and_then(|value| {
        if value == "grid" {
            return None;
        }
        let mut parts = value.split(',');
        let x: u32 = parts.next().unwrap().trim().parse().unwrap();
        let y: u32 = parts.next().unwrap().trim().parse().unwrap();
        Some(TilePx {
            x,
            y,
            w: 512,
            h: 512,
        })
    });
    println!(
        "page parity: {} page={page} scale={scale} tile={tile:?} grid={grid}",
        book.display()
    );

    let native = PdfSceneEngine::new();
    let (native_doc, _) = native
        .open(&book, None)
        .map_err(|error| format!("native open: {error:?}"))?;
    println!(
        "native fallback reason: {:?}",
        native.fallback_reason(native_doc, page)
    );

    let mupdf = MupdfEngine::new(1);
    let (mupdf_doc, _) = mupdf
        .open(&book, None)
        .map_err(|error| format!("MuPDF open: {error:?}"))?;

    if grid {
        // Product deep zoom asks for the visible tiles of one page. The scene
        // cache makes the first tile pay compilation; MuPDF re-runs the page for
        // every tile. Measure both in the same process, after open, no text pass.
        let (native_first, native_total, native_tiles) =
            render_grid(&native, native_doc, page, scale)?;
        let (mupdf_first, mupdf_total, mupdf_tiles) = render_grid(&mupdf, mupdf_doc, page, scale)?;
        println!(
            "grid native first={native_first:.2} total={native_total:.2} ms; MuPDF first={mupdf_first:.2} total={mupdf_total:.2} ms"
        );
        let mut max_bad = 0usize;
        let mut bad_tiles = 0usize;
        let mut mean_sum = 0.0f64;
        for (actual, expected) in native_tiles.iter().zip(&mupdf_tiles) {
            let diff = difference(actual, expected)?;
            max_bad = max_bad.max(diff.stable_bad);
            bad_tiles += usize::from(diff.stable_bad > 0);
            mean_sum += diff.mean;
        }
        let tiles = native_tiles.len();
        println!(
            "grid tiles={tiles} stable_bad_max={max_bad} tiles_with_bad={bad_tiles} mean_avg={:.4}",
            mean_sum / tiles as f64
        );
        if let Some(path) = std::env::var_os("KITAB_PARITY_SUMMARY") {
            use std::io::Write;
            let mut file = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(path)?;
            writeln!(
                file,
                "{page}\t{scale}\tgrid\t{tiles}\t{max_bad}\t{bad_tiles}\t{native_first:.2}\t{native_total:.2}\t{mupdf_first:.2}\t{mupdf_total:.2}"
            )?;
        }
        native.close(native_doc);
        mupdf.close(mupdf_doc);
        return Ok(());
    }

    // Routing changes must not change what the reader can select or copy.
    let native_text = native.page_text(native_doc, page).unwrap_or_default();
    let mupdf_text = mupdf.page_text(mupdf_doc, page).unwrap_or_default();
    let native_compact = native_text.split_whitespace().collect::<Vec<_>>().join(" ");
    let mupdf_compact = mupdf_text.split_whitespace().collect::<Vec<_>>().join(" ");
    std::fs::write(
        out.join(format!("page-{page}-text-native.txt")),
        &native_text,
    )?;
    std::fs::write(out.join(format!("page-{page}-text-mupdf.txt")), &mupdf_text)?;
    println!(
        "text: native {} chars, MuPDF {} chars, equal={}",
        native_compact.chars().count(),
        mupdf_compact.chars().count(),
        native_compact == mupdf_compact
    );
    if native_compact != mupdf_compact {
        let at = native_compact
            .chars()
            .zip(mupdf_compact.chars())
            .position(|(a, b)| a != b)
            .unwrap_or(native_compact.len().min(mupdf_compact.len()));
        let snippet = |value: &str| {
            value
                .chars()
                .skip(at.saturating_sub(12))
                .take(40)
                .collect::<String>()
        };
        println!(
            "  first difference at {at}: native {snippet:?}",
            snippet = snippet(&native_compact)
        );
        println!("  MuPDF {snippet:?}", snippet = snippet(&mupdf_compact));
    }

    let request = RenderRequest {
        page,
        scale,
        rotation: 0,
        tile,
        generation: 0,
    };
    let started = std::time::Instant::now();
    let actual = native
        .render(native_doc, request)
        .map_err(|error| format!("native render: {error}"))?
        .ok_or("native render produced nothing")?;
    let native_ms = started.elapsed().as_secs_f64() * 1000.0;
    let started = std::time::Instant::now();
    let expected = match mupdf.render(mupdf_doc, request) {
        Ok(Some(bitmap)) => bitmap,
        Ok(None) => return Err("MuPDF render produced nothing".into()),
        Err(error) => return Err(format!("MuPDF render: {error}").into()),
    };
    let mupdf_ms = started.elapsed().as_secs_f64() * 1000.0;

    let diff = difference(&actual, &expected)?;
    println!(
        "native {}x{} {native_ms:.2} ms; MuPDF {mupdf_ms:.2} ms",
        actual.width, actual.height
    );
    println!(
        "mean={:.6} max={} over2={} over8={} pixels={} ({:.6}% over2) common={}x{} stable_pixels={} stable_bad={} stable_max={}",
        diff.mean,
        diff.max,
        diff.over_2,
        diff.over_8,
        diff.pixels,
        100.0 * diff.over_2 as f64 / diff.pixels as f64,
        diff.width,
        diff.height,
        diff.stable_pixels,
        diff.stable_bad,
        diff.stable_max
    );

    let suffix = tile.map_or_else(
        || format!("page-{page}-s{scale}"),
        |t| format!("page-{page}-s{scale}-t{}-{}", t.x, t.y),
    );
    if std::env::var_os("KITAB_PARITY_NO_IMAGE").is_none() {
        save_png(&out.join(format!("{suffix}-native.png")), &actual)?;
        save_png(&out.join(format!("{suffix}-mupdf.png")), &expected)?;
    }
    if let Some(path) = std::env::var_os("KITAB_PARITY_SUMMARY") {
        use std::io::Write;
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)?;
        writeln!(
            file,
            "{page}\t{scale}\t{:.6}\t{:.4}\t{}\t{}\t{}\t{:.2}\t{:.2}\t{}",
            diff.mean,
            100.0 * diff.over_2 as f64 / diff.pixels as f64,
            diff.stable_pixels,
            diff.stable_bad,
            diff.stable_max,
            native_ms,
            mupdf_ms,
            native_compact == mupdf_compact
        )?;
    }

    native.close(native_doc);
    mupdf.close(mupdf_doc);
    Ok(())
}
