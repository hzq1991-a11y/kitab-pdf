//! Sequential distinct tile requests measure preprocessing reuse, independently of GPU output caching.
use kitab_core::{ImageDecodeQuality, ImageRenderSettings, ImageScaling, RenderRequest, TilePx};
use kitab_engine_pdf::PdfSceneEngine;
use kitab_ui::engine::DocEngine;
use std::{path::PathBuf, time::Instant};

fn main() {
    let args: Vec<_> = std::env::args().collect();
    let path = PathBuf::from(
        args.get(1)
            .expect("area_tile_probe <pdf> <output.json> [page] [scale] [gpu]"),
    );
    let out = PathBuf::from(args.get(2).expect("output.json"));
    let page = args.get(3).map_or(0, |v| v.parse().unwrap());
    let scale: f32 = args.get(4).map_or(0.75, |v| v.parse().unwrap());
    let gpu = args.get(5).is_some_and(|s| s == "gpu");
    println!(
        "Area tile probe: {} page={page} scale={scale} gpu={gpu}",
        path.display()
    );
    let engine = PdfSceneEngine::new();
    engine.set_image_render_settings(ImageRenderSettings {
        decode: ImageDecodeQuality::Full,
        scaling: ImageScaling::Area,
    });
    if gpu {
        engine.warm_gpu();
    }
    let (doc, _) = engine.open(&path, None).expect("open");
    let mut rows = Vec::new();
    for i in 0..15u32 {
        let req = RenderRequest {
            page,
            scale,
            rotation: 0,
            tile: Some(TilePx {
                x: 16 + i * 7,
                y: 16 + i * 5,
                w: 128,
                h: 128,
            }),
            generation: 0,
        };
        let start = Instant::now();
        let (hash, shared) = if gpu {
            let rendered = engine.render_shared(doc, req).unwrap().unwrap();
            (0, matches!(rendered, kitab_core::Rendered::Shared(_)))
        } else {
            let bitmap = engine.render(doc, req).unwrap().unwrap();
            let elapsed = start.elapsed().as_secs_f64() * 1000.0;
            let hash = bitmap.bgra.iter().fold(0xcbf29ce484222325u64, |h, b| {
                (h ^ u64::from(*b)).wrapping_mul(0x100000001b3)
            });
            rows.push(serde_json::json!({"index": i, "ms": elapsed, "hash": format!("{hash:016x}"), "shared": false}));
            continue;
        };
        rows.push(serde_json::json!({"index": i, "ms": start.elapsed().as_secs_f64()*1000.0, "hash": hash, "shared": shared}));
    }
    let mut warm: Vec<_> = rows[1..]
        .iter()
        .map(|r| r["ms"].as_f64().unwrap())
        .collect();
    warm.sort_by(f64::total_cmp);
    let report = serde_json::json!({"path":path,"page":page,"scale":scale,"gpu":gpu,"first_ms":rows[0]["ms"],"warm_median_ms":warm[warm.len()/2],"gpu_cache_hits":engine.gpu_cache_hits(),"rows":rows});
    std::fs::write(out, serde_json::to_vec_pretty(&report).unwrap()).unwrap();
    println!(
        "first={} ms warm_median={} ms GPU result hits={}",
        report["first_ms"], report["warm_median_ms"], report["gpu_cache_hits"]
    );
    engine.close(doc);
}
