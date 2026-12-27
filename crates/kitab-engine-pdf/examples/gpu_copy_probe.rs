//! D87: synchronous real engine GPU requests; copy clocks exclude readback/hash.
//! PDF OUT PAGE SCALE bilinear|area auto|full [on|off]
use kitab_core::{
    ImageDecodeQuality, ImageRenderSettings, ImageScaling, RenderRequest, Rendered, TilePx,
};
use kitab_engine_pdf::PdfSceneEngine;
use kitab_ui::engine::DocEngine;
use std::{path::PathBuf, time::Instant};
#[path = "support/gpu_copy_readback.rs"]
mod support;

fn main() {
    let args: Vec<_> = std::env::args().collect();
    let path = PathBuf::from(
        args.get(1)
            .expect("PDF OUT PAGE SCALE bilinear|area auto|full [on|off]"),
    );
    let out = args.get(2).expect("OUT");
    let page: u32 = args[3].parse().unwrap();
    let scale: f32 = args[4].parse().unwrap();
    let area = args[5] == "area";
    let full = args[6] == "full";
    let enabled = args.get(7).is_none_or(|x| x != "off");
    assert!(scale.is_finite() && scale > 0.0);
    for name in [
        "KITAB_PDF_NO_GPU",
        "KITAB_PDF_NO_GPU_CACHE",
        "KITAB_PDF_PIPELINE_TRACE",
    ] {
        assert!(std::env::var_os(name).is_none(), "unset {name}");
    }
    println!(
        "GPU copy probe: {} page={page} scale={scale} area={area} full={full} metrics={enabled}",
        path.display()
    );
    let engine = PdfSceneEngine::new();
    let start = Instant::now();
    engine.warm_gpu();
    let warm_gpu_ms = start.elapsed().as_secs_f64() * 1000.0;
    engine.set_image_render_settings(ImageRenderSettings {
        decode: if full {
            ImageDecodeQuality::Full
        } else {
            ImageDecodeQuality::Automatic
        },
        scaling: if area {
            ImageScaling::Area
        } else {
            ImageScaling::Bilinear
        },
    });
    let (doc, info) = engine.open(&path, None).expect("open");
    assert!(page < info.page_count);
    let size = info.page_sizes[page as usize];
    let whole = RenderRequest {
        page,
        scale,
        rotation: 0,
        tile: None,
        generation: 0,
    };
    let mut rows = Vec::new();
    let mut whole_reference: Option<Vec<u8>> = None;
    let mut whole_diffs = Vec::new();
    let mut sample = |label: &str, req: RenderRequest| {
        let before = engine.gpu_counts();
        let hits = engine.gpu_cache_hits();
        let ((result, wall_ms), stats) = kitab_render_gpu::copy_metrics::capture(enabled, || {
            let started = Instant::now();
            let result = engine.render_shared(doc, req);
            (result, started.elapsed().as_secs_f64() * 1000.0)
        });
        // Read pixels only after both request and copy timers have stopped.
        let mut pixel_diff = serde_json::Value::Null;
        let (outcome, width, height, hash, ink_pixels, mask) = match result {
            Ok(Some(Rendered::Shared(image))) => {
                let pixels = support::read_shared(image.handle, image.width, image.height);
                let hash = hash(&pixels);
                if let Some(dir) = std::env::var_os("KITAB_GPU_PIXEL_REFERENCES") {
                    let tile = req.tile.map_or_else(
                        || "whole".to_string(),
                        |t| format!("{}-{}-{}-{}", t.x, t.y, t.w, t.h),
                    );
                    let key = format!(
                        "{}-{:08x}-{tile}-{}.png",
                        req.page,
                        req.scale.to_bits(),
                        image.mask.is_some()
                    );
                    pixel_diff = support::compare_pixels(
                        &PathBuf::from(dir).join(key),
                        &pixels,
                        image.width,
                        image.height,
                        image.mask.is_some(),
                    );
                }
                if req.page == page && req.tile.is_none() && req.scale == scale {
                    if let Some(reference) = &whole_reference {
                        assert_eq!(reference.len(), pixels.len());
                        let mut max = 0u8;
                        let mut changed = 0usize;
                        let mut over_one = 0usize;
                        let mut sum = 0u64;
                        let mut alpha_changed = 0usize;
                        for (index, (a, b)) in reference.iter().zip(&pixels).enumerate() {
                            let d = a.abs_diff(*b);
                            max = max.max(d);
                            changed += usize::from(d != 0);
                            over_one += usize::from(d > 1);
                            sum += u64::from(d);
                            if !image.mask.is_some() && index % 4 == 3 {
                                alpha_changed += usize::from(d != 0);
                            }
                        }
                        whole_diffs.push(serde_json::json!({"label":label,"max":max,"changed_channels":changed,"over_one":over_one,"sum":sum,"alpha_changed":alpha_changed,"bytes":pixels.len()}));
                        if changed != 0 && std::env::var_os("KITAB_GPU_DUMP_DIFF").is_some() {
                            std::fs::write(format!("{out}.reference.raw"), reference).unwrap();
                            std::fs::write(format!("{out}.changed.raw"), &pixels).unwrap();
                        }
                    } else {
                        whole_reference = Some(pixels.clone());
                    }
                }
                let ink = if image.mask.is_some() {
                    pixels.iter().filter(|c| **c > 15).count()
                } else {
                    pixels
                        .chunks_exact(4)
                        .filter(|p| p[..3].iter().any(|c| *c < 240))
                        .count()
                };
                (
                    "shared".to_string(),
                    image.width,
                    image.height,
                    hash,
                    ink,
                    image.mask.is_some(),
                )
            }
            Ok(Some(Rendered::Bytes(image))) => {
                let hash = hash(&image.bgra);
                let ink = image
                    .bgra
                    .chunks_exact(4)
                    .filter(|p| p[..3].iter().any(|c| *c < 240))
                    .count();
                (
                    "bytes".to_string(),
                    image.width,
                    image.height,
                    hash,
                    ink,
                    false,
                )
            }
            Ok(None) => ("cancelled".to_string(), 0, 0, String::new(), 0, false),
            Err(error) => (format!("error: {error:?}"), 0, 0, String::new(), 0, false),
        };
        let after = engine.gpu_counts();
        let hits = engine.gpu_cache_hits() - hits;
        let copy_ms = (stats.full_ns + stats.crop_ns) as f64 / 1e6;
        println!(
            "{label}: {outcome} {wall_ms:.3} ms copy={copy_ms:.4} ms full={} crop={} hits={hits}",
            stats.full_count, stats.crop_count
        );
        serde_json::json!({
            "label":label,"scale":req.scale,"tile":req.tile.map(|t|serde_json::json!({"x":t.x,"y":t.y,"w":t.w,"h":t.h})),
            "outcome":outcome,"width":width,"height":height,"hash":hash,"ink_pixels":ink_pixels,"mask":mask,
            "wall_ms":wall_ms,"draws":after.0-before.0,"fallbacks":after.1-before.1,"hits":hits,
            "full_count":stats.full_count,"full_bytes":stats.full_bytes,"full_ms":stats.full_ns as f64/1e6,
            "crop_count":stats.crop_count,"crop_bytes":stats.crop_bytes,"crop_ms":stats.crop_ns as f64/1e6,
            "crop_whole_count":stats.crop_whole_count,"size_rejects":stats.size_rejects,
            "reused_count":stats.reused_count,"reused_bytes":stats.reused_bytes,
            "memory":support::process_memory(),"pixel_diff":pixel_diff
        })
    };
    let reader_tiles = args.get(8).is_some_and(|x| x == "reader-tiles");
    if reader_tiles {
        // Mirror reader/tiles.rs: a slow page still needs >2 Mpx; other
        // pages tile above the viewport cap (8..24 Mpx), or the 8192 edge.
        let slow = args.get(9).is_some_and(|x| x == "slow");
        let cap_mpix: f32 = args.get(10).map_or(8.0, |x| x.parse().unwrap());
        assert!((8.0..=24.0).contains(&cap_mpix));
        let (dw, dh) = (size.w * scale, size.h * scale);
        let pixels = dw * dh;
        let slow = slow && pixels > 2.0e6;
        let deep = slow || pixels > cap_mpix * 1.0e6 || dw.max(dh) > 8192.0;
        let picture_scale = if deep {
            scale * (2.0e6 / pixels).sqrt().min(8192.0 / dw.max(dh)).min(1.0)
        } else {
            scale
        };
        engine.set_gpu_cache_enabled(true);
        rows.push(sample(
            "reader-picture",
            RenderRequest {
                scale: picture_scale,
                ..whole
            },
        ));
        let churn = args.get(11).is_some_and(|x| x == "churn");
        if churn && info.page_count > 1 {
            // Uncached tiles of other PDF pages occupy the atlas without
            // creating whole-image Blob entries. Returning to the original
            // page can therefore hit its CPU blob after GPU eviction.
            for index in 1..=4u32 {
                let other = (page + index) % info.page_count;
                let other_size = info.page_sizes[other as usize];
                rows.push(sample(
                    "reader-intervening",
                    RenderRequest {
                        page: other,
                        scale: 1.0,
                        tile: Some(TilePx {
                            x: (other_size.w * 0.25) as u32,
                            y: (other_size.h * 0.3) as u32,
                            w: 512,
                            h: 512,
                        }),
                        ..whole
                    },
                ));
            }
        }
        if deep {
            // One 1125x865-device-pixel viewport at the page's upper left,
            // then the newly exposed row after scrolling down by one tile.
            // Coordinates and clipped edge sizes match request_tiles_in.
            let (width, height) = (dw.ceil() as u32, dh.ceil() as u32);
            let visible_columns = width.div_ceil(512).min(3);
            let visible_rows = height.div_ceil(512).min(2);
            let mut last = whole;
            for ty in 0..(visible_rows + 1).min(height.div_ceil(512)) {
                for tx in 0..visible_columns {
                    let req = RenderRequest {
                        tile: Some(TilePx {
                            x: tx * 512,
                            y: ty * 512,
                            w: 512.min(width - tx * 512),
                            h: 512.min(height - ty * 512),
                        }),
                        ..whole
                    };
                    let label = if ty < visible_rows {
                        "reader-visible"
                    } else {
                        "reader-scroll"
                    };
                    rows.push(sample(label, req));
                    last = req;
                }
            }
            rows.push(sample("reader-hit", last));
        }
        assert_eq!(engine.gpu_readbacks(), 0);
        let counts = engine.gpu_counts();
        engine.close(doc);
        let report = serde_json::json!({"path":path,"page":page,"scale":scale,"area":area,"full":full,
            "metrics_enabled":enabled,"warm_gpu_ms":warm_gpu_ms,
            "reader":{"deep":deep,"slow":slow,"churn":churn,"cap_mpix":cap_mpix,"pixels":pixels,"picture_scale":picture_scale,"viewport_device_px":[1125,865]},
            "draws":counts.0,"fallbacks":counts.1,"hits":engine.gpu_cache_hits(),
            "memory_closed":support::process_memory(),"rows":rows,"whole_diffs":whole_diffs});
        std::fs::write(out, serde_json::to_vec_pretty(&report).unwrap()).unwrap();
        return;
    }
    let tiles_only = args.get(8).is_some_and(|x| x == "tiles-only");
    let zoom = args.get(8).is_some_and(|x| x == "zoom");
    if zoom {
        // A zoom burst inside one detail tier: the source bytes are the same,
        // only the scale changes. The last pass clears the completed-request
        // cache so every step really encodes and copies (D1 A/B).
        let scales = [1.0f32, 1.05, 1.1, 1.15, 1.2, 1.25, 1.3, 1.35];
        engine.set_gpu_cache_enabled(true);
        rows.push(sample("zoom-warm", whole));
        for &zoom_scale in &scales {
            rows.push(sample(
                "zoom",
                RenderRequest {
                    scale: zoom_scale,
                    ..whole
                },
            ));
        }
        for &zoom_scale in &scales {
            rows.push(sample(
                "zoom-hit",
                RenderRequest {
                    scale: zoom_scale,
                    ..whole
                },
            ));
        }
        engine.set_gpu_cache_enabled(false);
        engine.set_gpu_cache_enabled(true);
        let first = rows.len();
        for &zoom_scale in &scales {
            rows.push(sample(
                "zoom-redraw",
                RenderRequest {
                    scale: zoom_scale,
                    ..whole
                },
            ));
        }
        let pass = &rows[first..];
        let total =
            |field: &str| -> f64 { pass.iter().filter_map(|row| row.get(field)?.as_f64()).sum() };
        let count =
            |field: &str| -> u64 { pass.iter().filter_map(|row| row.get(field)?.as_u64()).sum() };
        let wall = total("wall_ms");
        let copy = total("full_ms") + total("crop_ms");
        let full_count = count("full_count");
        let full_bytes = count("full_bytes");
        let reused_count = count("reused_count");
        let reused_bytes = count("reused_bytes");
        let draws = count("draws");
        let hits = count("hits");
        println!(
            "zoom-redraw: {wall:.1} ms wall, {copy:.1} ms copy, {full_count} full copies, {reused_count} reused, {draws} draws, {hits} hits"
        );
        let zoom_summary = serde_json::json!({
            "scales": scales,
            "redraw_wall_ms": wall,
            "redraw_copy_ms": copy,
            "redraw_full_count": full_count,
            "redraw_full_bytes": full_bytes,
            "redraw_reused_count": reused_count,
            "redraw_reused_bytes": reused_bytes,
            "redraw_draws": draws,
            "redraw_hits": hits,
            "redraw_memory": support::process_memory(),
        });
        let counts = engine.gpu_counts();
        engine.close(doc);
        let report = serde_json::json!({"path":path,"page":page,"scale":scale,"area":area,"full":full,
            "metrics_enabled":enabled,"warm_gpu_ms":warm_gpu_ms,"zoom":zoom_summary,
            "draws":counts.0,"fallbacks":counts.1,"hits":engine.gpu_cache_hits(),
            "memory_closed":support::process_memory(),"rows":rows,"whole_diffs":whole_diffs});
        std::fs::write(out, serde_json::to_vec_pretty(&report).unwrap()).unwrap();
        return;
    }
    engine.set_gpu_cache_enabled(false);
    if !tiles_only {
        rows.push(sample("cold-whole", whole));
        for _ in 0..7 {
            rows.push(sample("warm-whole", whole));
        }
    }
    engine.set_gpu_cache_enabled(true);
    engine.release_gpu_textures();
    if !tiles_only {
        rows.push(sample("cache-miss", whole));
        for _ in 0..3 {
            rows.push(sample("cache-hit", whole));
        }
        rows.push(sample(
            "scale-ulp-miss",
            RenderRequest {
                scale: f32::from_bits(scale.to_bits() + 1),
                ..whole
            },
        ));
        engine.release_gpu_textures();
        rows.push(sample("released-miss", whole));
    }
    for tile_size in [128, 512] {
        let req = RenderRequest {
            tile: Some(TilePx {
                x: (size.w * scale * 0.25) as u32,
                y: (size.h * scale * 0.3) as u32,
                w: tile_size,
                h: tile_size,
            }),
            ..whole
        };
        for i in 0..8 {
            let base = req.tile.unwrap();
            let moving = RenderRequest {
                tile: Some(TilePx {
                    x: base.x + i * 7,
                    y: base.y + i * 5,
                    ..base
                }),
                ..req
            };
            rows.push(sample(&format!("moving-{tile_size}"), moving));
            if i == 7 {
                rows.push(sample(&format!("tile-hit-{tile_size}"), moving));
            }
        }
    }
    assert_eq!(
        engine.gpu_readbacks(),
        0,
        "timed display path must not read back"
    );
    let counts = engine.gpu_counts();
    engine.close(doc);
    let report = serde_json::json!({"path":path,"page":page,"scale":scale,"area":area,"full":full,"metrics_enabled":enabled,
        "warm_gpu_ms":warm_gpu_ms,"draws":counts.0,"fallbacks":counts.1,"hits":engine.gpu_cache_hits(),
        "memory_closed":support::process_memory(),"rows":rows,"whole_diffs":whole_diffs});
    std::fs::write(out, serde_json::to_vec_pretty(&report).unwrap()).unwrap();
}

fn hash(bytes: &[u8]) -> String {
    let hash = bytes.iter().fold(0xcbf29ce484222325u64, |h, b| {
        (h ^ u64::from(*b)).wrapping_mul(0x100000001b3)
    });
    format!("{hash:016x}")
}
