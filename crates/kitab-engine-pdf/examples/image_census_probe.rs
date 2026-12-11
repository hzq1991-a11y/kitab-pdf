//! E3: how often does the pipeline decode the same raster image more than once?
//!
//! Compiles every page once (full page, no tile) with the image census on, then reports
//! decode counts, bytes and time per page plus the repeat structure: the same stream key
//! decoded twice on one page (repeated `Do`), on different pages (a shared background or
//! mask), or at two different pixel sizes (quality upgrade).
//!
//! ```text
//! cargo run --release -p kitab-engine-pdf --example image_census_probe -- \
//!     <file.pdf> <out.json> [max_pages] [scale] [upgrade_scale] [dump.bgra] [dump_page]
//! ```
//!
//! `upgrade_scale` re-renders page 0 at a deeper detail after the sweep, which is the
//! "quality upgrade decodes again what page 0 already decoded" measurement; omit to skip.
//! The census is diagnostic: it changes no pixels and no decode decisions.
use kitab_core::{ImageDecodeQuality, ImageRenderSettings, ImageScaling, RenderRequest};
use kitab_engine_pdf::PdfSceneEngine;
use kitab_pdf_scene::census;
use kitab_ui::engine::DocEngine;
use std::{
    collections::HashMap,
    path::PathBuf,
    time::{Duration, Instant},
};

/// One decoded pixel size of one stream: the same object at another detail is another key.
type DecodeKey = (u128, u32, u32);

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let path = PathBuf::from(args.get(1).expect(
        "usage: image_census_probe <pdf> <out.json> [max_pages] [scale] [upgrade_scale] [dump.bgra] [dump_page]",
    ));
    let out = args.get(2).expect("out.json");
    let max_pages: u32 = args
        .get(3)
        .and_then(|value| value.parse().ok())
        .unwrap_or(u32::MAX);
    let scale: f32 = args
        .get(4)
        .and_then(|value| value.parse().ok())
        .unwrap_or(1.0);
    let upgrade_scale: Option<f32> = args
        .get(5)
        .and_then(|value| value.parse::<f32>().ok())
        .filter(|value| *value > 1.0);
    let dump_page: Option<PathBuf> = args.get(6).map(PathBuf::from);
    let dump_index: u32 = args
        .get(7)
        .and_then(|value| value.parse().ok())
        .unwrap_or(0);

    census::enable();
    let engine = PdfSceneEngine::new();
    engine.set_image_render_settings(ImageRenderSettings {
        decode: ImageDecodeQuality::Automatic,
        scaling: ImageScaling::Bilinear,
    });
    let (doc, info) = engine.open(&path, None).expect("open pdf");
    let pages = max_pages.min(info.page_count);
    println!(
        "{} pages (compiling {pages} at scale {scale}), upgrade {}",
        info.page_count,
        upgrade_scale.map_or_else(|| "off".to_owned(), |value| value.to_string())
    );

    let mut rows = Vec::new();
    let mut streams: HashMap<DecodeKey, StreamUse> = HashMap::new();
    let mut decoded_sizes: HashMap<(u32, u32), u64> = HashMap::new();
    let mut by_filter: HashMap<String, FilterTotals> = HashMap::new();
    let mut totals = Totals::default();
    let mut within_page = Totals::default();
    let mut across_page = Totals::default();

    for page in 0..pages {
        census::reset();
        let started = Instant::now();
        let bitmap = engine
            .render(
                doc,
                RenderRequest {
                    page,
                    scale,
                    rotation: 0,
                    tile: None,
                    generation: u64::from(page) + 1,
                },
            )
            .expect("render")
            .expect("bitmap");
        let wall = ms(started.elapsed());

        let decodes = census::take();
        if page == dump_index {
            if let Some(dump) = &dump_page {
                std::fs::write(dump, &bitmap.bgra).unwrap();
                println!(
                    "dumped page {page} {}x{} to {}",
                    bitmap.width,
                    bitmap.height,
                    dump.display()
                );
            }
        }
        let mut on_page: Vec<DecodeKey> = Vec::new();
        let mut row = Totals::default();
        for decode in &decodes {
            let key: DecodeKey = (decode.key, decode.width, decode.height);
            *decoded_sizes
                .entry((decode.width, decode.height))
                .or_default() += 1;
            let first_on_page = !on_page.contains(&key);
            let first_overall = !streams.contains_key(&key);
            let bytes = decode.bytes() as u64;
            let elapsed = decode.duration;

            let stream = streams.entry(key).or_default();
            stream.count += 1;
            stream.decode_ms += ms(elapsed);
            if stream.pages.last().copied() != Some(page) {
                stream.pages.push(page);
            }

            if first_on_page {
                on_page.push(key);
                if !first_overall {
                    across_page.repeats += 1;
                    across_page.bytes += bytes;
                    across_page.decode_ms += ms(elapsed);
                }
            } else {
                within_page.repeats += 1;
                within_page.bytes += bytes;
                within_page.decode_ms += ms(elapsed);
            }

            row.decodes += 1;
            row.bytes += bytes;
            row.decode_ms += ms(elapsed);
            totals.decodes += 1;
            totals.bytes += bytes;
            totals.decode_ms += ms(elapsed);
        }
        let mut format_totals: HashMap<String, FilterTotals> = HashMap::new();
        // Fall back to the decoded pixel format when a stream declares no filter, so every
        // decode still lands in a bucket a reader can interpret.
        for decode in &decodes {
            let label = if !decode.filters.is_empty() {
                decode.filters.clone()
            } else if !decode.format.is_empty() {
                decode.format.to_owned()
            } else {
                "none".to_owned()
            };
            for bucket in [
                by_filter.entry(label.clone()).or_default(),
                format_totals.entry(label).or_default(),
            ] {
                bucket.count += 1;
                bucket.decode_ms += ms(decode.duration.saturating_sub(decode.convert));
                bucket.convert_ms += ms(decode.convert);
                bucket.bytes += decode.bytes() as u64;
            }
        }
        let mut formats: Vec<_> = format_totals
            .into_iter()
            .map(|(filters, totals)| {
                serde_json::json!({
                    "filters": filters,
                    "count": totals.count,
                    "decode_ms": round(totals.decode_ms),
                    "convert_ms": round(totals.convert_ms),
                    "bytes": totals.bytes,
                })
            })
            .collect();
        formats.sort_by(|a, b| {
            b["decode_ms"]
                .as_f64()
                .unwrap_or(0.0)
                .total_cmp(&a["decode_ms"].as_f64().unwrap_or(0.0))
        });
        rows.push(serde_json::json!({
            "page": page,
            "jpeg_decode_ms": round(decodes.iter().map(|d| ms(d.jpeg_decode)).sum()),
            "jpeg_convert_ms": round(decodes.iter().map(|d| ms(d.jpeg_convert)).sum()),
            "formats": formats,
            "pixel_hash": format!("{:016x}", bitmap.bgra.iter().fold(0xcbf29ce484222325u64, |h, b| (h ^ u64::from(*b)).wrapping_mul(0x100000001b3))),
            "wall_ms": round(wall),
            "decode_ms": round(row.decode_ms),
            "decodes": row.decodes,
            "bytes": row.bytes,
            "unique": on_page.len(),
            "bitmap": [bitmap.width, bitmap.height],
        }));
    }

    let repeated_streams = streams.values().filter(|used| used.count > 1).count();
    let mut repeats: Vec<(&DecodeKey, &StreamUse)> =
        streams.iter().filter(|(_, used)| used.count > 1).collect();
    repeats.sort_by(|a, b| {
        let a_bytes = a.0.2 as u64 * a.0.1 as u64 * a.1.count * 4;
        let b_bytes = b.0.2 as u64 * b.0.1 as u64 * b.1.count * 4;
        b_bytes.cmp(&a_bytes)
    });
    let top: Vec<_> = repeats
        .iter()
        .take(10)
        .map(|((key, width, height), used)| {
            serde_json::json!({
                "key": format!("{key:032x}"),
                "width": width,
                "height": height,
                "count": used.count,
                "pages": used.pages,
                "bytes": u64::from(*width) * u64::from(*height) * used.count * 4,
            })
        })
        .collect();

    let upgrade = upgrade_scale.map(|upgrade_scale| {
        census::reset();
        let started = Instant::now();
        let _ = engine
            .render(
                doc,
                RenderRequest {
                    page: 0,
                    scale: upgrade_scale,
                    rotation: 0,
                    tile: None,
                    generation: 9_000,
                },
            )
            .expect("render upgrade")
            .expect("bitmap");
        let wall = ms(started.elapsed());
        let decodes = census::take();
        let mut sizes: HashMap<u128, Vec<(u32, u32)>> = HashMap::new();
        for decode in &decodes {
            let entry = sizes.entry(decode.key).or_default();
            let size = (decode.width, decode.height);
            if !entry.contains(&size) {
                entry.push(size);
            }
        }
        let already: Vec<_> = sizes
            .keys()
            .filter(|key| streams.keys().any(|(seen, _, _)| seen == *key))
            .collect();
        serde_json::json!({
            "scale": upgrade_scale,
            "wall_ms": round(wall),
            "decodes": decodes.len(),
            "streams": sizes.len(),
            "streams_already_decoded": already.len(),
            "sizes": sizes
                .iter()
                .take(8)
                .map(|(key, sizes)| serde_json::json!({"key": format!("{key:032x}"), "sizes": sizes}))
                .collect::<Vec<_>>(),
        })
    });

    let mut size_rows: Vec<(&(u32, u32), &u64)> = decoded_sizes.iter().collect();
    size_rows.sort_by(|a, b| b.1.cmp(a.1).then(a.0.cmp(b.0)));
    let decoded_size_rows: Vec<_> = size_rows
        .iter()
        .take(5)
        .map(|((width, height), count)| {
            serde_json::json!({
                "width": width,
                "height": height,
                "count": count,
                "megapixels": round(f64::from(*width) * f64::from(*height) / 1e6),
            })
        })
        .collect();

    let mut by_filter_rows: Vec<_> = by_filter
        .iter()
        .map(|(filters, totals)| {
            serde_json::json!({
                "filters": filters,
                "count": totals.count,
                "decode_ms": round(totals.decode_ms),
                "convert_ms": round(totals.convert_ms),
                "bytes": totals.bytes,
            })
        })
        .collect();
    by_filter_rows.sort_by(|a, b| {
        b["decode_ms"]
            .as_f64()
            .unwrap_or(0.0)
            .total_cmp(&a["decode_ms"].as_f64().unwrap_or(0.0))
    });

    let summary = serde_json::json!({
        "file": path,
        "page_count": info.page_count,
        "compiled_pages": pages,
        "scale": scale,
        "totals": {
            "decodes": totals.decodes,
            "bytes": totals.bytes,
            "decode_ms": round(totals.decode_ms),
            "streams": streams.len(),
        },
        "by_filter": by_filter_rows,
        "within_page": repeat_row(&within_page),
        "across_page": repeat_row(&across_page),
        "decoded_sizes": decoded_size_rows,
        "repeated_streams": repeated_streams,
        "top_repeats": top,
        "upgrade": upgrade,
        "memory": process_memory(),
        "pages": rows,
    });
    std::fs::write(out, serde_json::to_vec_pretty(&summary).unwrap()).unwrap();
    for row in &by_filter_rows {
        println!(
            "filter {:<24} count {:<4} decode {:>9.1} ms  convert {:>9.1} ms",
            row["filters"].as_str().unwrap_or("?"),
            row["count"],
            row["decode_ms"].as_f64().unwrap_or(0.0),
            row["convert_ms"].as_f64().unwrap_or(0.0),
        );
    }
    println!(
        "decodes {} ({} streams, {} bytes, {:.1} ms) | within-page {} | across-page {} | repeated streams {}",
        totals.decodes,
        streams.len(),
        totals.bytes,
        totals.decode_ms,
        within_page.repeats,
        across_page.repeats,
        repeated_streams,
    );
    engine.close(doc);
}

fn repeat_row(totals: &Totals) -> serde_json::Value {
    serde_json::json!({
        "repeats": totals.repeats,
        "bytes": totals.bytes,
        "decode_ms": round(totals.decode_ms),
    })
}

fn ms(duration: Duration) -> f64 {
    duration.as_secs_f64() * 1000.0
}

fn round(value: f64) -> f64 {
    (value * 1000.0).round() / 1000.0
}

#[cfg(windows)]
fn process_memory() -> serde_json::Value {
    use std::ffi::c_void;
    // PROCESS_MEMORY_COUNTERS_EX: OS peak counters include transient allocations
    // between samples, so they show a second full-size decode buffer if one exists.
    #[repr(C)]
    #[derive(Default)]
    struct Counters {
        cb: u32,
        faults: u32,
        peak_working: usize,
        working: usize,
        peak_paged_pool: usize,
        paged_pool: usize,
        peak_nonpaged_pool: usize,
        nonpaged_pool: usize,
        pagefile: usize,
        peak_pagefile: usize,
        private: usize,
    }
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetCurrentProcess() -> *mut c_void;
        fn K32GetProcessMemoryInfo(process: *mut c_void, counters: *mut Counters, size: u32)
        -> i32;
    }
    let mut counters = Counters::default();
    counters.cb = std::mem::size_of::<Counters>() as u32;
    let ok = unsafe {
        K32GetProcessMemoryInfo(
            GetCurrentProcess(),
            &mut counters,
            std::mem::size_of::<Counters>() as u32,
        )
    };
    if ok == 0 {
        return serde_json::Value::Null;
    }
    serde_json::json!({"peak_working_bytes":counters.peak_working,
        "peak_commit_bytes":counters.peak_pagefile})
}

#[cfg(not(windows))]
fn process_memory() -> serde_json::Value {
    serde_json::Value::Null
}

#[derive(Default)]
struct Totals {
    decodes: u64,
    repeats: u64,
    bytes: u64,
    decode_ms: f64,
}

#[derive(Default)]
struct StreamUse {
    count: u64,
    decode_ms: f64,
    pages: Vec<u32>,
}

/// Decode and conversion time attributed to one source filter chain (E1).
#[derive(Default)]
struct FilterTotals {
    count: u64,
    decode_ms: f64,
    convert_ms: f64,
    bytes: u64,
}
