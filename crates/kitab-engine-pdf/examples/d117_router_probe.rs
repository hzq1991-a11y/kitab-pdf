//! Router-level probe for the adaptive PDF renderer policy.
//!
//! ```text
//! d117_router_probe <pdf> <page-1-based> [auto|gpu|cpu] [out]
//! ```

use std::fmt::Write as _;
use std::path::PathBuf;
use std::time::Instant;

use kitab_core::{RenderRequest, Rendered};
use kitab_engine_pdf::{PdfSceneEngine, RendererPolicy, RoutingEngine};
use kitab_ui::engine::DocEngine;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args().skip(1);
    let path = PathBuf::from(
        args.next()
            .ok_or("usage: d117_router_probe <pdf> <page> [auto|gpu|cpu] [out]")?,
    );
    let page: u32 = args.next().ok_or("page?")?.parse()?;
    let requested_policy = args.next();
    let engine = RoutingEngine::new(
        PdfSceneEngine::new(),
        kitab_engine_mupdf::MupdfEngine::new(1),
    );
    if let Some(value) = requested_policy.as_deref() {
        let policy = match value {
            "auto" => RendererPolicy::Auto,
            "gpu" => RendererPolicy::Gpu,
            "cpu" => RendererPolicy::Cpu,
            other => return Err(format!("unknown policy {other:?}").into()),
        };
        engine.set_renderer_policy(policy);
    }
    let (doc, info) = engine
        .open(&path, None)
        .map_err(|error| format!("open failed: {error:?}"))?;
    if page == 0 || page > info.page_count {
        return Err(format!("page {page} outside 1..={}", info.page_count).into());
    }
    engine.warm_gpu_now();
    let mut out = String::new();
    let mut line = |text: String| {
        println!("{text}");
        let _ = writeln!(out, "{text}");
    };
    line(format!(
        "ROUTER file={} page={page} pages={} policy={:?} cache_disabled={}",
        path.display(),
        info.page_count,
        engine.renderer_policy(),
        std::env::var_os("KITAB_PDF_NO_GPU_CACHE").is_some()
    ));
    line(format!(
        "ROUTER_AFTER_WARM counts={:?} policy_skips={} cache_hits={}",
        engine.gpu_counts(),
        engine.gpu_policy_skips(),
        engine.gpu_cache_hits()
    ));
    let scales = [1.0f32, 1.31, 2.0, 3.0, 4.0];
    for pass in 1..=2 {
        for &scale in &scales {
            let started = Instant::now();
            let result = engine.render_shared(
                doc,
                RenderRequest {
                    page: page - 1,
                    scale,
                    rotation: 0,
                    tile: None,
                    generation: 0,
                },
            )?;
            let ms = started.elapsed().as_secs_f64() * 1000.0;
            let kind = match result {
                Some(Rendered::Shared(shared)) => format!(
                    "gpu {}x{} handle=0x{:x}",
                    shared.width, shared.height, shared.handle
                ),
                Some(Rendered::Bytes(bitmap)) => {
                    format!("cpu-bytes {}x{}", bitmap.width, bitmap.height)
                }
                None => "none".to_string(),
            };
            line(format!(
                "ROUTER_WHOLE pass={pass} scale={scale:.3} ms={ms:.2} result={kind} counts={:?} policy_skips={} cache_hits={}",
                engine.gpu_counts(),
                engine.gpu_policy_skips(),
                engine.gpu_cache_hits()
            ));
        }
    }
    if let Some(output) = args.next() {
        std::fs::write(output, out)?;
    }
    engine.close(doc);
    Ok(())
}
