//! Concurrent cold/warm requests with exact CPU-pixel hashes and OS memory peaks.
use kitab_core::{ImageDecodeQuality, ImageRenderSettings, ImageScaling, RenderRequest, TilePx};
use kitab_engine_pdf::PdfSceneEngine;
use kitab_ui::engine::DocEngine;
use std::{path::PathBuf, sync::Barrier, time::Instant};
fn main() {
    let args: Vec<_> = std::env::args().collect();
    let path = PathBuf::from(
        args.get(1)
            .expect("PDF OUT [same|pages] [bilinear|area] [same|spread] [workers] [rounds] [auto|high|full] [scale] [page] [moving] [ink]"),
    );
    let out = args.get(2).expect("OUT");
    let same = args.get(3).is_some_and(|s| s == "same");
    let area = args.get(4).is_some_and(|s| s == "area");
    let spread = args.get(5).is_some_and(|s| s == "spread");
    let workers = args
        .get(6)
        .and_then(|s| s.parse::<u32>().ok())
        .unwrap_or(4)
        .clamp(1, 32);
    let rounds = args
        .get(7)
        .and_then(|s| s.parse::<u32>().ok())
        .unwrap_or(1)
        .clamp(1, 8);
    let decode = match args.get(8).map(String::as_str) {
        Some("auto") | Some("automatic") => ImageDecodeQuality::Automatic,
        Some("high") => ImageDecodeQuality::High,
        _ => ImageDecodeQuality::Full,
    };
    let fixed_scale = args
        .get(9)
        .and_then(|s| s.parse::<f32>().ok())
        .unwrap_or(0.35);
    assert!(fixed_scale.is_finite() && fixed_scale > 0.0);
    let first_page = args
        .get(10)
        .and_then(|s| s.parse::<u32>().ok())
        .unwrap_or(0);
    let moving = args.get(11).is_some_and(|s| s == "moving");
    println!(
        "Scene probe: {} same={same} area={area} spread={spread} workers={workers} rounds={rounds} decode={} scale={fixed_scale} page={first_page} moving={moving}",
        path.display(),
        decode.id()
    );
    let memory_before = process_memory();
    let cache_mib = std::env::var("KITAB_PDF_IMAGE_CACHE_MIB").unwrap_or_else(|_| "128".into());
    println!("image cache MiB: {cache_mib}");
    let engine = PdfSceneEngine::new();
    engine.set_image_render_settings(ImageRenderSettings {
        decode,
        scaling: if area {
            ImageScaling::Area
        } else {
            ImageScaling::Bilinear
        },
    });
    let (doc, info) = engine.open(&path, None).expect("open");
    let memory_open = process_memory();
    let ink = args.get(12).is_some_and(|s| s == "ink");
    let page_sizes = &info.page_sizes;
    let barrier = Barrier::new(workers as usize);
    let start = Instant::now();
    let mut rows = Vec::new();
    let mut memory_rounds = Vec::new();
    let mut cache_rounds = Vec::new();
    let mut round_ms = Vec::new();
    assert!(first_page < info.page_count);
    for round in 0..rounds {
        let round_start = Instant::now();
        rows.extend(std::thread::scope(|scope| {
            let jobs: Vec<_> = (0..workers).map(|index| {
                let engine = &engine;
                let barrier = &barrier;
                let page = if same { first_page } else { (first_page + index) % info.page_count };
                scope.spawn(move || {
                    let scale = if spread { 0.15 + 0.1 * index as f32 } else { fixed_scale };
                    let position = index + if moving { round * workers } else { 0 };
                    let size = page_sizes[page as usize];
                    let (base_x, base_y) = if ink { ((size.w * scale * 0.25) as u32, (size.h * scale * 0.3) as u32) } else { (16, 16) };
                    let tile = TilePx { x: base_x + position * 7, y: base_y + position * 5, w: 128, h: 128 };
                    let req = RenderRequest { page, scale, rotation: 0, tile: Some(tile), generation: 0 };
                    barrier.wait();
                    let started = Instant::now();
                    let bitmap = engine.render(doc, req).expect("render").expect("not cancelled");
                    let ms = started.elapsed().as_secs_f64() * 1000.;
                    let hash = bitmap.bgra.iter().fold(0xcbf29ce484222325u64, |h, b| (h ^ u64::from(*b)).wrapping_mul(0x100000001b3));
                    let ink_pixels = bitmap.bgra.chunks_exact(4).filter(|p| p[..3].iter().any(|c| *c < 240)).count();
                    serde_json::json!({"round":round,"index":index,"page":page,"scale":scale,"tile":{"x":tile.x,"y":tile.y,"w":tile.w,"h":tile.h},"ms":ms,"width":bitmap.width,"height":bitmap.height,"hash":format!("{hash:016x}"),"ink_pixels":ink_pixels})
                })
            }).collect();
            jobs.into_iter().map(|job| job.join().expect("worker")).collect::<Vec<_>>()
        }));
        round_ms.push(round_start.elapsed().as_secs_f64() * 1000.);
        memory_rounds.push(process_memory());
        let stats = engine.image_cache_stats(doc).expect("open doc");
        cache_rounds.push(serde_json::json!({
            "hits": stats.hits, "misses": stats.misses, "bytes": stats.bytes
        }));
    }
    let wall_ms = start.elapsed().as_secs_f64() * 1000.;
    let cache_final = engine.image_cache_stats(doc).expect("open doc");
    engine.close(doc);
    let memory_closed = process_memory();
    std::fs::write(
        out,
        serde_json::to_vec_pretty(&serde_json::json!({
            "path":path,"same":same,"area":area,"spread":spread,"workers":workers,"rounds":rounds,
            "fixed_scale":fixed_scale,"first_page":first_page,"moving":moving,"ink":ink,
            "cache_mib":cache_mib,"round_ms":round_ms,
            "wall_ms":wall_ms,"rows":rows,"memory_before":memory_before,"memory_open":memory_open,
            "memory_rounds":memory_rounds,"cache_rounds":cache_rounds,
            "cache_final":{"hits":cache_final.hits,"misses":cache_final.misses,"bytes":cache_final.bytes},
            "memory_closed":memory_closed
        }))
        .unwrap(),
    )
    .unwrap();
    println!("wall={wall_ms:.3} ms");
}

#[cfg(windows)]
fn process_memory() -> serde_json::Value {
    use std::ffi::c_void;
    // PROCESS_MEMORY_COUNTERS_EX has the base structure plus PrivateUsage.
    // The OS peak counters include transient allocations between our samples.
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
