//! D114 audit: count glyph work in compiled scenes and time scene preparation,
//! Vello encoding/submission and GPU completion for real text-heavy pages.
//!
//! usage: d114_glyph_probe <pdf> <pages: all | a,b,c> [scale ...]
use kitab_pdf_scene::device::compile_page_at;
use kitab_pdf_scene::hayro_syntax::Pdf;
use kitab_pdf_scene::{
    Item, PageScene, clear_glyph_cache, clear_parsed_font_cache, glyph_cache_stats,
    parsed_font_cache_stats,
};
use kitab_render_gpu::GpuRenderer;
use std::collections::{HashMap, HashSet};
use std::time::Instant;

fn fnv(bytes: &[u8]) -> u64 {
    let mut h = 0xcbf29ce484222325u64;
    for b in bytes {
        h ^= u64::from(*b);
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

fn outline_signature(path: &kitab_pdf_scene::kurbo::BezPath) -> u64 {
    use kitab_pdf_scene::kurbo::PathEl;
    let mut bytes = Vec::new();
    for el in path.elements() {
        match el {
            PathEl::MoveTo(p) => {
                bytes.push(0);
                bytes.extend_from_slice(&p.x.to_bits().to_le_bytes());
                bytes.extend_from_slice(&p.y.to_bits().to_le_bytes());
            }
            PathEl::LineTo(p) => {
                bytes.push(1);
                bytes.extend_from_slice(&p.x.to_bits().to_le_bytes());
                bytes.extend_from_slice(&p.y.to_bits().to_le_bytes());
            }
            PathEl::QuadTo(p, q) => {
                bytes.push(2);
                for r in [p, q] {
                    bytes.extend_from_slice(&r.x.to_bits().to_le_bytes());
                    bytes.extend_from_slice(&r.y.to_bits().to_le_bytes());
                }
            }
            PathEl::CurveTo(p, q, r) => {
                bytes.push(3);
                for s in [p, q, r] {
                    bytes.extend_from_slice(&s.x.to_bits().to_le_bytes());
                    bytes.extend_from_slice(&s.y.to_bits().to_le_bytes());
                }
            }
            PathEl::ClosePath => bytes.push(4),
        }
    }
    fnv(&bytes)
}

#[derive(Default)]
struct Stats {
    items: usize,
    glyph: usize,
    fill: usize,
    stroke: usize,
    image: usize,
    clip: usize,
    group: usize,
    mask: usize,
    glyph_elements: usize,
    nonempty_glyphs: usize,
}

fn stats(page: &PageScene) -> (Stats, usize, usize) {
    let mut s = Stats::default();
    let mut unique: HashSet<u64> = HashSet::new();
    let mut unique_transform: HashSet<(u64, [u64; 4])> = HashSet::new();
    for item in &page.items {
        s.items += 1;
        match item {
            Item::Glyph {
                outline, transform, ..
            } => {
                s.glyph += 1;
                let els = outline.elements().len();
                s.glyph_elements += els;
                if els > 0 {
                    s.nonempty_glyphs += 1;
                }
                let sig = outline_signature(outline);
                unique.insert(sig);
                let c = transform.as_coeffs();
                unique_transform.insert((
                    sig,
                    [
                        c[0].to_bits(),
                        c[1].to_bits(),
                        c[2].to_bits(),
                        c[3].to_bits(),
                    ],
                ));
            }
            Item::Fill { .. } => s.fill += 1,
            Item::Stroke { .. } => s.stroke += 1,
            Item::Image { .. } => s.image += 1,
            Item::PushClip { .. } | Item::PopClip => s.clip += 1,
            Item::PushGroup { .. } | Item::PopGroup => s.group += 1,
            Item::PushMask(_) | Item::PopMask => s.mask += 1,
        }
    }
    (s, unique.len(), unique_transform.len())
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().collect();
    let pdf_path = args
        .get(1)
        .ok_or("usage: d114_glyph_probe <pdf> <pages: all|a,b> [scales...]")?;
    let pages_arg = args.get(2).map(String::as_str).unwrap_or("all");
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
    let page_count = pdf.pages().len();
    let pages: Vec<usize> = if pages_arg == "all" {
        (0..page_count).collect()
    } else {
        pages_arg
            .split(',')
            .map(|s| s.trim().parse::<usize>())
            .collect::<Result<_, _>>()?
    };
    let mut renderer = GpuRenderer::new()?;
    clear_glyph_cache();
    clear_parsed_font_cache();
    let compile_repeats: usize = std::env::var("KITAB_PROBE_COMPILE_REPEATS")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(1)
        .max(1);
    println!(
        "pdf={pdf_path} pages={page_count} adapter={}",
        renderer.adapter().name
    );
    let mut totals = HashMap::new();
    for &page in &pages {
        if page >= page_count {
            println!("page {page} out of range");
            continue;
        }
        let cache_before = glyph_cache_stats();
        let fonts_before = parsed_font_cache_stats();
        let mut compile_times = Vec::new();
        let mut compiled = None;
        for _ in 0..compile_repeats {
            let t0 = Instant::now();
            let result = compile_page_at(&pdf, page, 2.0)?;
            compile_times.push(t0.elapsed().as_secs_f64() * 1000.0);
            compiled = Some(result);
        }
        let (scene, skipped, info) = compiled.expect("at least one compile");
        compile_times.sort_by(f64::total_cmp);
        let compile_ms = compile_times[compile_times.len() / 2];
        let cache_after = glyph_cache_stats();
        let fonts_after = parsed_font_cache_stats();
        let (st, unique, unique_t) = stats(&scene);
        let dims = (scene.width, scene.height);
        println!(
            "PAGE {page} dims={}x{} compile={compile_ms:.2}ms (n={} min={:.2} max={:.2}) skipped={skipped} items={} glyph={} (nonempty={}, elements={} avg={:.1} unique_outline={} unique_outline_xform={}) fill={} stroke={} image={} clip={} group={} mask={}",
            dims.0,
            dims.1,
            compile_repeats,
            compile_times[0],
            compile_times[compile_times.len() - 1],
            st.items,
            st.glyph,
            st.nonempty_glyphs,
            st.glyph_elements,
            if st.glyph > 0 {
                st.glyph_elements as f64 / st.glyph as f64
            } else {
                0.0
            },
            unique,
            unique_t,
            st.fill,
            st.stroke,
            st.image,
            st.clip,
            st.group,
            st.mask
        );
        println!(
            "  glyph_cache: hits+={} misses+={} inserts+={} evictions+={} entries={} bytes={}",
            cache_after.hits - cache_before.hits,
            cache_after.misses - cache_before.misses,
            cache_after.inserts - cache_before.inserts,
            cache_after.evictions - cache_before.evictions,
            cache_after.entries,
            cache_after.bytes
        );
        println!(
            "  font_cache: hits+={} misses+={} inserts+={} evictions+={} entries={} bytes={}",
            fonts_after.hits - fonts_before.hits,
            fonts_after.misses - fonts_before.misses,
            fonts_after.inserts - fonts_before.inserts,
            fonts_after.evictions - fonts_before.evictions,
            fonts_after.entries,
            fonts_after.bytes
        );
        let bounds = scene.item_bounds();
        for &scale in &scales {
            // CPU scene preparation only (does not touch the GPU).
            let t = Instant::now();
            let mut prep = 0.0;
            for _ in 0..5 {
                let start = Instant::now();
                let built = kitab_render_gpu::scene::to_vello_tile_culled_payloads(
                    &scene,
                    kitab_pdf_scene::kurbo::Affine::scale(scale),
                    kitab_pdf_scene::kurbo::Rect::new(
                        0.0,
                        0.0,
                        f64::from(scene.width),
                        f64::from(scene.height),
                    ),
                    &bounds,
                    None,
                );
                prep += start.elapsed().as_secs_f64() * 1000.0;
                drop(built);
                let _ = t;
            }
            let page_prepare = prep / 5.0;
            let mut times = Vec::new();
            let mut split = Vec::new();
            let width = (f64::from(scene.width) * scale).round() as u32;
            let height = (f64::from(scene.height) * scale).round() as u32;
            let repeats = if width as u64 * height as u64 > 8_000_000 {
                3
            } else {
                7
            };
            for _ in 0..repeats + 1 {
                let start = Instant::now();
                let result = renderer.render_page_with(&scene, scale, Some(&bounds));
                if result.is_err() {
                    break;
                }
                times.push(start.elapsed().as_secs_f64() * 1000.0);
                let r = renderer.last_render_timings();
                split.push((
                    r.prepare_ns as f64 / 1e6,
                    r.encode_submit_ns as f64 / 1e6,
                    r.wait_ns as f64 / 1e6,
                ));
            }
            times.sort_by(f64::total_cmp);
            let median = |v: &mut Vec<f64>| {
                v.sort_by(f64::total_cmp);
                v.get(v.len() / 2).copied().unwrap_or(f64::NAN)
            };
            let mut p = split.iter().map(|x| x.0).collect::<Vec<_>>();
            let mut e = split.iter().map(|x| x.1).collect::<Vec<_>>();
            let mut w = split.iter().map(|x| x.2).collect::<Vec<_>>();
            println!(
                "  whole scale={scale:.2} {width}x{height} scene_prepare_ext={page_prepare:.3}ms render_total={:.3}ms (prepare={:.3} encode={:.3} wait={:.3}) n={}",
                median(&mut times),
                median(&mut p),
                median(&mut e),
                median(&mut w),
                times.len()
            );
            // Center 512x512 tile at this scale, the deep-zoom unit.
            let (ox, oy) = (
                (width / 2).saturating_sub(256),
                (height / 2).saturating_sub(256),
            );
            let mut ttimes = Vec::new();
            let mut tsplit = Vec::new();
            for _ in 0..repeats + 1 {
                let start = Instant::now();
                let result = renderer.render_tile_with_check(
                    &scene,
                    scale,
                    (ox, oy),
                    (512, 512),
                    Some(&bounds),
                    &|| true,
                );
                if result.is_err() {
                    break;
                }
                ttimes.push(start.elapsed().as_secs_f64() * 1000.0);
                let r = renderer.last_render_timings();
                tsplit.push((
                    r.prepare_ns as f64 / 1e6,
                    r.encode_submit_ns as f64 / 1e6,
                    r.wait_ns as f64 / 1e6,
                ));
            }
            let mut p = tsplit.iter().map(|x| x.0).collect::<Vec<_>>();
            let mut e = tsplit.iter().map(|x| x.1).collect::<Vec<_>>();
            let mut w = tsplit.iter().map(|x| x.2).collect::<Vec<_>>();
            println!(
                "  tile@({ox},{oy}) 512 scale={scale:.2} render_total={:.3}ms (prepare={:.3} encode={:.3} wait={:.3}) n={}",
                median(&mut ttimes),
                median(&mut p),
                median(&mut e),
                median(&mut w),
                ttimes.len()
            );
        }
        totals.insert(
            page,
            (st.items, st.glyph, unique, info.diagnostics.outline_glyphs),
        );
    }
    Ok(())
}
