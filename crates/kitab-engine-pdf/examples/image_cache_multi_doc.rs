//! Retained image-cache bytes across two open documents (D2b).
//!
//! Renders the same tiles on two image-heavy documents, re-renders the first one to show
//! it still hits, then closes the documents and reports the retained bytes after each
//! step. `KITAB_PDF_IMAGE_CACHE_SHARED=0` gives every document its own budget, which is
//! the shape the numbers have to be compared against.
use kitab_core::{ImageDecodeQuality, ImageRenderSettings, ImageScaling, RenderRequest, TilePx};
use kitab_engine_pdf::PdfSceneEngine;
use kitab_ui::engine::{DocEngine, DocHandle};
use std::{path::PathBuf, time::Instant};

fn main() {
    let args: Vec<_> = std::env::args().collect();
    let first_path = PathBuf::from(args.get(1).expect("FIRST.pdf SECOND.pdf OUT.json [pages]"));
    let second_path = PathBuf::from(args.get(2).expect("SECOND.pdf"));
    let out = args.get(3).expect("OUT.json");
    let pages = args
        .get(4)
        .and_then(|value| value.parse::<u32>().ok())
        .unwrap_or(2)
        .clamp(1, 8);
    let shared = std::env::var("KITAB_PDF_IMAGE_CACHE_SHARED").map_or(true, |value| value != "0");
    let mib = std::env::var("KITAB_PDF_IMAGE_CACHE_MIB").unwrap_or_else(|_| "unset".into());

    let engine = PdfSceneEngine::new();
    engine.set_image_render_settings(ImageRenderSettings {
        decode: ImageDecodeQuality::Automatic,
        scaling: ImageScaling::Bilinear,
    });
    let (first, first_info) = engine.open(&first_path, None).expect("open first");
    let (second, second_info) = engine.open(&second_path, None).expect("open second");
    println!(
        "doc1 {} pages, doc2 {} pages, shared={shared}, cache MiB={mib}",
        first_info.page_count, second_info.page_count
    );

    let mut steps = Vec::new();
    let mut step = |label: &str, elapsed: f64| {
        let row = snapshot(&engine, first, second, shared, label, elapsed);
        println!(
            "{label:<18} doc1 {:?} doc2 {:?} retained {}/{} bytes in {elapsed:.1} ms",
            row.0, row.1, row.2, row.3
        );
        steps.push(row.4);
    };

    let (ms, _) = render_doc(&engine, first, first_info.page_count, pages);
    step("after doc1", ms);
    let (ms, _) = render_doc(&engine, second, second_info.page_count, pages);
    step("after doc2", ms);
    // Back to the first document: a shared budget must not have thrown its images away
    // in this two-document workload, so this pass should report hits.
    let (ms, _) = render_doc(&engine, first, first_info.page_count, pages);
    step("doc1 again", ms);
    engine.close(second);
    step("after close doc2", 0.0);
    engine.close(first);
    step("after close doc1", 0.0);

    std::fs::write(
        out,
        serde_json::to_vec_pretty(&serde_json::json!({
            "first": first_path,
            "second": second_path,
            "pages": pages,
            "shared": shared,
            "cache_mib": mib,
            "steps": steps,
        }))
        .unwrap(),
    )
    .unwrap();
}

/// Renders four 128 px tiles on each of `pages` pages and returns the wall time.
fn render_doc(engine: &PdfSceneEngine, doc: DocHandle, page_count: u32, pages: u32) -> (f64, u64) {
    let mut hash = 0u64;
    let started = Instant::now();
    for page in 0..pages.min(page_count) {
        for tile in 0..4u32 {
            let req = RenderRequest {
                page,
                scale: 0.35,
                rotation: 0,
                tile: Some(TilePx {
                    x: tile * 96,
                    y: 32 + tile * 48,
                    w: 128,
                    h: 128,
                }),
                generation: 0,
            };
            let bitmap = engine
                .render(doc, req)
                .expect("render")
                .expect("not cancelled");
            hash = hash.wrapping_add(bitmap.bgra.iter().map(|b| u64::from(*b)).sum::<u64>());
        }
    }
    (started.elapsed().as_secs_f64() * 1000.0, hash)
}

/// `(doc1 stats, doc2 stats, retained bytes, total bytes, json row)`.
fn snapshot(
    engine: &PdfSceneEngine,
    first: DocHandle,
    second: DocHandle,
    shared: bool,
    label: &str,
    elapsed: f64,
) -> (
    Option<CacheRow>,
    Option<CacheRow>,
    usize,
    usize,
    serde_json::Value,
) {
    let a = engine.image_cache_stats(first).map(CacheRow::of);
    let b = engine.image_cache_stats(second).map(CacheRow::of);
    let arena = engine.image_cache_arena_stats();
    let retained = if shared {
        arena.bytes
    } else {
        a.map_or(0, |row| row.bytes) + b.map_or(0, |row| row.bytes)
    };
    let row = serde_json::json!({
        "step": label,
        "doc1": a.map(|row| serde_json::json!({"hits": row.hits, "misses": row.misses, "bytes": row.bytes})),
        "doc2": b.map(|row| serde_json::json!({"hits": row.hits, "misses": row.misses, "bytes": row.bytes})),
        "shared": shared,
        "shared_bytes": arena.bytes,
        "retained_bytes": retained,
        "ms": elapsed,
        "memory": process_memory(),
    });
    (a, b, retained, arena.bytes, row)
}

#[derive(Clone, Copy)]
struct CacheRow {
    hits: u64,
    misses: u64,
    bytes: usize,
}

impl CacheRow {
    fn of(stats: kitab_render_cpu::image_cache::CacheStats) -> Self {
        Self {
            hits: stats.hits,
            misses: stats.misses,
            bytes: stats.bytes,
        }
    }
}

impl std::fmt::Debug for CacheRow {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "(h={} m={} b={})",
            self.hits, self.misses, self.bytes
        )
    }
}

#[cfg(windows)]
fn process_memory() -> serde_json::Value {
    use std::ffi::c_void;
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
    assert_ne!(
        ok,
        0,
        "GetProcessMemoryInfo: {}",
        std::io::Error::last_os_error()
    );
    serde_json::json!({"working_bytes":counters.working,"peak_working_bytes":counters.peak_working,
        "private_bytes":counters.private,"peak_commit_bytes":counters.peak_pagefile})
}

#[cfg(not(windows))]
fn process_memory() -> serde_json::Value {
    serde_json::Value::Null
}
