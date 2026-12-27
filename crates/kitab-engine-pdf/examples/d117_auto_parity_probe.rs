//! Byte-for-byte check that `Auto` on this adapter returns the same CPU output
//! as an explicit `Cpu` routing policy for a high-item, image-free page.
//!
//! ```text
//! d117_auto_parity_probe <pdf> <page-1-based> [out]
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
            .ok_or("usage: d117_auto_parity_probe <pdf> <page> [out]")?,
    );
    let page: u32 = args.next().ok_or("page?")?.parse()?;
    let output = args.next();
    let index = page.checked_sub(1).ok_or("page must be 1-based")?;

    let auto = RoutingEngine::new(
        PdfSceneEngine::new(),
        kitab_engine_mupdf::MupdfEngine::new(1),
    );
    auto.set_renderer_policy(RendererPolicy::Auto);
    let (auto_doc, auto_info) = auto
        .open(&path, None)
        .map_err(|error| format!("auto open failed: {error:?}"))?;
    auto.warm_gpu_now();

    let cpu = RoutingEngine::new(
        PdfSceneEngine::new(),
        kitab_engine_mupdf::MupdfEngine::new(1),
    );
    cpu.set_renderer_policy(RendererPolicy::Cpu);
    let (cpu_doc, cpu_info) = cpu
        .open(&path, None)
        .map_err(|error| format!("cpu open failed: {error:?}"))?;
    if auto_info.page_count != cpu_info.page_count || page > auto_info.page_count {
        return Err("document page count mismatch or page out of range".into());
    }

    let mut out = String::new();
    let mut line = |text: String| {
        println!("{text}");
        let _ = writeln!(out, "{text}");
    };
    line(format!(
        "PARITY file={} page={page} auto_policy={:?} cpu_policy={:?}",
        path.display(),
        auto.renderer_policy(),
        cpu.renderer_policy()
    ));
    for scale in [1.0f32, 1.31, 2.0, 3.0, 4.0] {
        let request = RenderRequest {
            page: index,
            scale,
            rotation: 0,
            tile: None,
            generation: 0,
        };
        let started = Instant::now();
        let auto_result = auto.render_shared(auto_doc, request)?;
        let auto_ms = started.elapsed().as_secs_f64() * 1000.0;
        let started = Instant::now();
        let cpu_result = cpu.render_shared(cpu_doc, request)?;
        let cpu_ms = started.elapsed().as_secs_f64() * 1000.0;
        match (auto_result, cpu_result) {
            (Some(Rendered::Bytes(auto_bitmap)), Some(Rendered::Bytes(cpu_bitmap))) => {
                let same_size = auto_bitmap.width == cpu_bitmap.width
                    && auto_bitmap.height == cpu_bitmap.height;
                let differing = if same_size && auto_bitmap.bgra.len() == cpu_bitmap.bgra.len() {
                    auto_bitmap
                        .bgra
                        .iter()
                        .zip(cpu_bitmap.bgra.iter())
                        .filter(|(left, right)| left != right)
                        .count()
                } else {
                    usize::MAX
                };
                line(format!(
                    "PARITY scale={scale:.3} auto_bytes={}x{} auto_ms={auto_ms:.2} cpu_bytes={}x{} cpu_ms={cpu_ms:.2} same_size={same_size} differing_bytes={differing} exact={}",
                    auto_bitmap.width,
                    auto_bitmap.height,
                    cpu_bitmap.width,
                    cpu_bitmap.height,
                    same_size && differing == 0
                ));
            }
            (auto_result, cpu_result) => {
                line(format!(
                    "PARITY scale={scale:.3} unexpected kinds: auto={:?} cpu={:?}",
                    auto_result.as_ref().map(kind),
                    cpu_result.as_ref().map(kind)
                ));
            }
        }
    }
    line(format!(
        "PARITY_FINAL auto_counts={:?} auto_skips={} auto_cache_hits={} cpu_counts={:?} cpu_skips={}",
        auto.gpu_counts(),
        auto.gpu_policy_skips(),
        auto.gpu_cache_hits(),
        cpu.gpu_counts(),
        cpu.gpu_policy_skips()
    ));
    auto.close(auto_doc);
    cpu.close(cpu_doc);
    if let Some(output) = output {
        std::fs::write(output, out)?;
    }
    Ok(())
}

fn kind(rendered: &Rendered) -> &'static str {
    match rendered {
        Rendered::Shared(_) => "gpu",
        Rendered::Bytes(_) => "cpu-bytes",
    }
}
