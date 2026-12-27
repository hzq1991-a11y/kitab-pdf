//! D115 audit: how much of GPU render time is glyph geometry vs other page work.
//!
//! usage: d115_text_probe <pdf> <pages: a,b> [scales...]
use kitab_pdf_scene::device::compile_page_at;
use kitab_pdf_scene::hayro_syntax::Pdf;
use kitab_pdf_scene::{FillRule, Item, PageScene, Paint};
use kitab_render_gpu::GpuRenderer;
use std::time::Instant;

fn variant(page: &PageScene, keep_glyphs: bool, keep_other: bool) -> PageScene {
    let items = page
        .items
        .iter()
        .filter(|item| match item {
            Item::Glyph { .. } => keep_glyphs,
            Item::Fill { .. } | Item::Stroke { .. } | Item::Image { .. } => keep_other,
            Item::PushClip { .. }
            | Item::PopClip
            | Item::PushGroup { .. }
            | Item::PopGroup
            | Item::PushMask(_)
            | Item::PopMask => true,
        })
        .cloned()
        .collect();
    PageScene {
        width: page.width,
        height: page.height,
        items,
    }
}

/// Merge consecutive opaque solid-colour glyphs into one page-space fill.
/// Opaque OVER is a union, so this is the same paint for overlapping glyphs.
fn merge_glyphs(page: &PageScene) -> (PageScene, usize, usize) {
    let mut out = Vec::with_capacity(page.items.len());
    let mut combined = kitab_pdf_scene::kurbo::BezPath::new();
    let mut active: Option<(Paint, usize)> = None;
    let mut glyphs = 0usize;
    let mut runs = 0usize;
    fn flush(
        out: &mut Vec<Item>,
        combined: &mut kitab_pdf_scene::kurbo::BezPath,
        active: &mut Option<(Paint, usize)>,
        runs: &mut usize,
    ) {
        if let Some((paint, _)) = active.take() {
            if !combined.elements().is_empty() {
                out.push(Item::Fill {
                    path: std::mem::take(combined),
                    paint,
                    rule: FillRule::NonZero,
                });
                *runs += 1;
            }
        }
    }
    for item in &page.items {
        if let Item::Glyph {
            outline,
            transform,
            paint,
        } = item
        {
            let opaque_solid = matches!(paint, Paint::Solid(c) if c.rgba[3] >= 1.0);
            if opaque_solid {
                let same = active.as_ref().is_some_and(|(p, _)| p == paint);
                if !same {
                    flush(&mut out, &mut combined, &mut active, &mut runs);
                    active = Some((paint.clone(), 0));
                }
                let mut local = outline.as_ref().clone();
                local.apply_affine(*transform);
                combined.extend(local.elements().iter().copied());
                if let Some((_, count)) = active.as_mut() {
                    *count += 1;
                }
                glyphs += 1;
                continue;
            }
        }
        flush(&mut out, &mut combined, &mut active, &mut runs);
        out.push(item.clone());
    }
    flush(&mut out, &mut combined, &mut active, &mut runs);
    (
        PageScene {
            width: page.width,
            height: page.height,
            items: out,
        },
        glyphs,
        runs,
    )
}

fn median(values: &mut [f64]) -> f64 {
    values.sort_by(f64::total_cmp);
    values.get(values.len() / 2).copied().unwrap_or(f64::NAN)
}

fn measure_vello_encode(page: &PageScene, scale: f64, repeats: usize) -> f64 {
    let bounds = page.item_bounds();
    let tile = kitab_pdf_scene::kurbo::Rect::new(0.0, 0.0, page.width as f64, page.height as f64);
    let mut times = Vec::new();
    for _ in 0..repeats {
        let start = Instant::now();
        let built = kitab_render_gpu::scene::to_vello_tile_culled_payloads(
            page,
            kitab_pdf_scene::kurbo::Affine::scale(scale),
            tile,
            &bounds,
            None,
        )
        .expect("vello encode");
        times.push(start.elapsed().as_secs_f64() * 1000.0);
        drop(built);
    }
    median(&mut times)
}

fn measure_page(
    renderer: &mut GpuRenderer,
    page: &PageScene,
    scale: f64,
    repeats: usize,
) -> (f64, f64, f64, f64) {
    let bounds = page.item_bounds();
    // Warm shaders and allocator for this exact scene shape.
    renderer
        .render_page_with(page, scale, Some(&bounds))
        .unwrap();
    let mut totals = Vec::new();
    let mut prepares = Vec::new();
    let mut encodes = Vec::new();
    let mut waits = Vec::new();
    for _ in 0..repeats {
        let start = Instant::now();
        renderer
            .render_page_with(page, scale, Some(&bounds))
            .unwrap();
        totals.push(start.elapsed().as_secs_f64() * 1000.0);
        let t = renderer.last_render_timings();
        prepares.push(t.prepare_ns as f64 / 1e6);
        encodes.push(t.encode_submit_ns as f64 / 1e6);
        waits.push(t.wait_ns as f64 / 1e6);
    }
    (
        median(&mut totals),
        median(&mut prepares),
        median(&mut encodes),
        median(&mut waits),
    )
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().collect();
    let pdf_path = args
        .get(1)
        .ok_or("usage: d115_text_probe <pdf> <pages: a,b> [scales...]")?;
    let pages: Vec<usize> = args
        .get(2)
        .map(String::as_str)
        .unwrap_or("9,80")
        .split(',')
        .map(|s| s.trim().parse())
        .collect::<Result<_, _>>()?;
    let scales: Vec<f64> = if args.len() > 3 {
        args[3..]
            .iter()
            .map(|s| s.parse::<f64>())
            .collect::<Result<_, _>>()?
    } else {
        vec![1.0, 2.0, 3.0]
    };
    let bytes = std::fs::read(pdf_path)?;
    let pdf = Pdf::new(bytes).map_err(|e| format!("open: {e:?}"))?;
    let mut renderer = GpuRenderer::new()?;
    println!(
        "pdf={pdf_path} pages={} adapter={}",
        pdf.pages().len(),
        renderer.adapter().name
    );
    for &page_index in &pages {
        let (full, _skipped, _info) = compile_page_at(&pdf, page_index, 2.0)?;
        let no_text = variant(&full, false, true);
        let text_only = variant(&full, true, false);
        let build_start = Instant::now();
        let (merged, merged_glyphs, merged_runs) = merge_glyphs(&full);
        let merged_build_ms = build_start.elapsed().as_secs_f64() * 1000.0;
        let glyphs = full
            .items
            .iter()
            .filter(|i| matches!(i, Item::Glyph { .. }))
            .count();
        let elements: usize = full
            .items
            .iter()
            .filter_map(|i| match i {
                Item::Glyph { outline, .. } => Some(outline.elements().len()),
                _ => None,
            })
            .sum();
        println!(
            "PAGE {page_index} items={} glyphs={glyphs} glyph_elements={elements} no_text_items={} text_only_items={}",
            full.items.len(),
            no_text.items.len(),
            text_only.items.len()
        );
        println!(
            "  merged_items={} merged_glyphs={merged_glyphs} runs={merged_runs} build_ms={merged_build_ms:.3}",
            merged.items.len()
        );
        let mut seen = std::collections::HashSet::new();
        let mut unique_elements = 0usize;
        for item in &full.items {
            if let Item::Glyph { outline, .. } = item {
                if seen.insert(std::sync::Arc::as_ptr(outline) as usize) {
                    unique_elements += outline.elements().len();
                }
            }
        }
        println!(
            "  outline_alloc: occurrences={glyphs} unique_allocs={} total_elements={elements} unique_alloc_elements={unique_elements} saved_path_elements={} path_el_bytes={} saved_outline_bytes_est={}",
            seen.len(),
            elements.saturating_sub(unique_elements),
            std::mem::size_of::<kitab_pdf_scene::kurbo::PathEl>(),
            elements
                .saturating_sub(unique_elements)
                .saturating_mul(std::mem::size_of::<kitab_pdf_scene::kurbo::PathEl>()),
        );
        for &scale in &scales {
            let full_enc = measure_vello_encode(&full, scale, 7);
            let note_enc = measure_vello_encode(&no_text, scale, 7);
            let text_enc = measure_vello_encode(&text_only, scale, 7);
            let merged_enc = measure_vello_encode(&merged, scale, 7);
            let (full_t, full_p, full_e, full_w) = measure_page(&mut renderer, &full, scale, 7);
            let (note_t, note_p, note_e, note_w) = measure_page(&mut renderer, &no_text, scale, 7);
            let (text_t, text_p, text_e, text_w) =
                measure_page(&mut renderer, &text_only, scale, 7);
            let (merged_t, merged_p, merged_e, merged_w) =
                measure_page(&mut renderer, &merged, scale, 7);
            println!(
                "  scale={scale:.2} vello_encode_ms full={full_enc:.3} no_text={note_enc:.3} text_only={text_enc:.3} glyph_delta={:.3}",
                full_enc - note_enc
            );
            println!(
                "  scale={scale:.2} render_ms full={full_t:.3} (prep {full_p:.3} enc {full_e:.3} wait {full_w:.3})"
            );
            println!(
                "  scale={scale:.2} render_ms no_text={note_t:.3} (prep {note_p:.3} enc {note_e:.3} wait {note_w:.3}) glyph_delta={:.3}",
                full_t - note_t
            );
            println!(
                "  scale={scale:.2} render_ms text_only={text_t:.3} (prep {text_p:.3} enc {text_e:.3} wait {text_w:.3})"
            );
            println!(
                "  scale={scale:.2} vello_encode_ms merged={merged_enc:.3} render_ms merged={merged_t:.3} (prep {merged_p:.3} enc {merged_e:.3} wait {merged_w:.3})"
            );
        }
    }
    Ok(())
}
