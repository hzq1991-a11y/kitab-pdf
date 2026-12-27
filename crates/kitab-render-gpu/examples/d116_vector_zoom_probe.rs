//! D116 diagnostic: what a dense vector page costs on the current GPU, at
//! whole-page zoom levels and on the 512-pixel tiles the reader requests.
//!
//! ```text
//! d116_vector_zoom_probe <pdf> <page-1-based> [output-file]
//! ```

use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use std::time::Instant;

use kitab_pdf_scene::hayro_syntax::Pdf;
use kitab_pdf_scene::kurbo::{Affine, BezPath, PathEl, Rect, Shape, Stroke};
use kitab_pdf_scene::{Item, PageScene, Paint, device::compile_page};
use kitab_render_gpu::{GpuRenderer, scene};

fn median(values: &mut [f64]) -> f64 {
    values.sort_by(f64::total_cmp);
    values.get(values.len() / 2).copied().unwrap_or(f64::NAN)
}

fn write_line(out: &mut String, line: impl AsRef<str>) {
    println!("{}", line.as_ref());
    let _ = writeln!(out, "{}", line.as_ref());
}

fn point_bits(out: &mut Vec<u64>, point: kitab_pdf_scene::kurbo::Point) {
    out.push(point.x.to_bits());
    out.push(point.y.to_bits());
}

fn path_bits(path: &BezPath) -> Vec<u64> {
    let mut out = Vec::with_capacity(1 + path.elements().len() * 7);
    out.push(path.elements().len() as u64);
    for element in path.elements() {
        match element {
            PathEl::MoveTo(p) => {
                out.push(u64::MAX - 0);
                point_bits(&mut out, *p);
            }
            PathEl::LineTo(p) => {
                out.push(u64::MAX - 1);
                point_bits(&mut out, *p);
            }
            PathEl::QuadTo(a, b) => {
                out.push(u64::MAX - 2);
                point_bits(&mut out, *a);
                point_bits(&mut out, *b);
            }
            PathEl::CurveTo(a, b, c) => {
                out.push(u64::MAX - 3);
                point_bits(&mut out, *a);
                point_bits(&mut out, *b);
                point_bits(&mut out, *c);
            }
            PathEl::ClosePath => out.push(u64::MAX - 4),
        }
    }
    out
}

fn paint_kind(paint: &Paint) -> u8 {
    match paint {
        Paint::Solid(_) => 0,
        Paint::Gradient(_) => 1,
        Paint::Image { .. } => 2,
    }
}

fn solid_bits(paint: &Paint) -> Option<[u32; 4]> {
    match paint {
        Paint::Solid(color) => Some(color.rgba.map(f32::to_bits)),
        _ => None,
    }
}

fn top_repeated(map: &HashMap<Vec<u64>, (usize, usize)>) -> Vec<(usize, usize)> {
    let mut top: Vec<(usize, usize)> = map
        .values()
        .filter(|(count, _)| *count > 1)
        .map(|(count, elements)| (*count, *elements))
        .collect();
    top.sort_unstable_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));
    top.truncate(6);
    top
}

fn census(out: &mut String, page: &PageScene) {
    let (mut fills, mut strokes, mut glyphs, mut images) = (0usize, 0usize, 0usize, 0usize);
    let (mut clips, mut pops, mut groups, mut masks) = (0usize, 0usize, 0usize, 0usize);
    let (mut fill_elements, mut stroke_elements, mut glyph_elements, mut clip_elements) =
        (0usize, 0usize, 0usize, 0usize);
    let mut fill_geom: HashMap<Vec<u64>, (usize, usize)> = HashMap::new();
    let mut stroke_geom: HashMap<Vec<u64>, (usize, usize)> = HashMap::new();
    let mut stroke_shapes: HashMap<(Vec<u64>, Vec<u64>), (usize, usize)> = HashMap::new();
    let mut fill_colors: HashSet<[u32; 4]> = HashSet::new();
    let mut stroke_colors: HashSet<[u32; 4]> = HashSet::new();
    let mut fill_kinds = [0usize; 3];
    let mut stroke_kinds = [0usize; 3];
    let mut widths: HashSet<u64> = HashSet::new();
    let mut glyph_allocs: HashSet<usize> = HashSet::new();
    let mut glyph_elements_unique = 0usize;
    let mut clip_paths: HashSet<Vec<u64>> = HashSet::new();
    let mut tiny_fills = 0usize;
    let mut tiny_strokes = 0usize;
    let mut fill_area = 0.0f64;
    let mut stroke_area = 0.0f64;
    let mut hairlines = 0usize;

    for item in &page.items {
        match item {
            Item::Fill { path, paint, .. } => {
                fills += 1;
                let elements = path.elements().len();
                fill_elements += elements;
                fill_kinds[paint_kind(paint) as usize] += 1;
                if let Some(bits) = solid_bits(paint) {
                    fill_colors.insert(bits);
                }
                let entry = fill_geom.entry(path_bits(path)).or_insert((0, elements));
                entry.0 += 1;
                entry.1 = elements;
                let bbox = path.bounding_box();
                let area = (bbox.width() * bbox.height()).max(0.0);
                fill_area += area;
                if area < 1.0 {
                    tiny_fills += 1;
                }
            }
            Item::Stroke {
                path,
                paint,
                stroke,
                transform,
            } => {
                strokes += 1;
                if stroke.width == 0.0 {
                    hairlines += 1;
                }
                let elements = path.elements().len();
                stroke_elements += elements;
                stroke_kinds[paint_kind(paint) as usize] += 1;
                if let Some(bits) = solid_bits(paint) {
                    stroke_colors.insert(bits);
                }
                widths.insert(stroke.width.to_bits());
                let bits = path_bits(path);
                let entry = stroke_geom.entry(bits.clone()).or_insert((0, elements));
                entry.0 += 1;
                entry.1 = elements;
                let shape = stroke_shape_key(stroke, transform);
                let entry = stroke_shapes.entry((bits, shape)).or_insert((0, elements));
                entry.0 += 1;
                entry.1 = elements;
                let bbox = (*transform * path).bounding_box();
                let area = (bbox.width() * bbox.height()).max(0.0);
                stroke_area += area;
                if area < 1.0 {
                    tiny_strokes += 1;
                }
            }
            Item::Glyph { outline, .. } => {
                glyphs += 1;
                glyph_elements += outline.elements().len();
                if glyph_allocs.insert(outline.as_ref() as *const BezPath as usize) {
                    glyph_elements_unique += outline.elements().len();
                }
            }
            Item::Image { .. } => images += 1,
            Item::PushClip { path, .. } => {
                clips += 1;
                clip_elements += path.elements().len();
                clip_paths.insert(path_bits(path));
            }
            Item::PopClip => pops += 1,
            Item::PushGroup { .. } => groups += 1,
            Item::PopGroup => {}
            Item::PushMask(_) => masks += 1,
            Item::PopMask => {}
        }
    }

    let fill_unique = fill_geom.len();
    let stroke_unique = stroke_geom.len();
    let stroke_shape_unique = stroke_shapes.len();
    let duplicate_fill_occurrences: usize = fill_geom
        .values()
        .filter(|(count, _)| *count > 1)
        .map(|(count, _)| count - 1)
        .sum();
    let duplicate_fill_elements: usize = fill_geom
        .values()
        .filter(|(count, _)| *count > 1)
        .map(|(count, elements)| (count - 1) * elements)
        .sum();
    let duplicate_stroke_occurrences: usize = stroke_geom
        .values()
        .filter(|(count, _)| *count > 1)
        .map(|(count, _)| count - 1)
        .sum();
    let duplicate_stroke_elements: usize = stroke_geom
        .values()
        .filter(|(count, _)| *count > 1)
        .map(|(count, elements)| (count - 1) * elements)
        .sum();
    let duplicate_stroke_shape_elements: usize = stroke_shapes
        .values()
        .filter(|(count, _)| *count > 1)
        .map(|(count, elements)| (count - 1) * elements)
        .sum();

    write_line(
        out,
        format!(
            "CENSUS items={} fills={fills} strokes={strokes} glyphs={glyphs} images={images} pushclips={clips} popclips={pops} pushgroups={groups} pushmasks={masks}",
            page.items.len()
        ),
    );
    write_line(
        out,
        format!(
            "CENSUS paths elements: fill={fill_elements} stroke={stroke_elements} glyph_occ={glyph_elements} glyph_unique={glyph_elements_unique} clip={clip_elements} clip_distinct_paths={}",
            clip_paths.len()
        ),
    );
    write_line(
        out,
        format!(
            "CENSUS paints: fill_solid={} fill_gradient={} fill_image={} / stroke_solid={} stroke_gradient={} stroke_image={} / distinct_solid_colors fill={} stroke={} / distinct_stroke_widths={} zero_width_hairline_strokes={hairlines}",
            fill_kinds[0],
            fill_kinds[1],
            fill_kinds[2],
            stroke_kinds[0],
            stroke_kinds[1],
            stroke_kinds[2],
            fill_colors.len(),
            stroke_colors.len(),
            widths.len()
        ),
    );
    write_line(
        out,
        format!(
            "CENSUS geometry duplicates: fill distinct={fill_unique} repeated_occ={duplicate_fill_occurrences} repeated_elements={duplicate_fill_elements}; stroke distinct={stroke_unique} repeated_occ={duplicate_stroke_occurrences} repeated_elements={duplicate_stroke_elements}; stroke_with_transform_distinct={stroke_shape_unique} repeated_elements={duplicate_stroke_shape_elements}"
        ),
    );
    write_line(
        out,
        format!(
            "CENSUS extent: fill_bbox_area_sum={fill_area:.1} stroke_bbox_area_sum={stroke_area:.1} tiny_fill_bbox_lt1={tiny_fills} tiny_stroke_bbox_lt1={tiny_strokes} top_fill_repeat={:?} top_stroke_repeat={:?}",
            top_repeated(&fill_geom),
            top_repeated(&stroke_geom)
        ),
    );
}

/// Per-scale bounds for device-width (PDF zero-width) hairlines. The shared
/// `item_bounds()` deliberately returns `None` for them, because their one
/// device pixel cannot be turned into a page-space radius without the scale.
fn hairline_bounds(page: &PageScene, base: &[Option<Rect>], scale: f64) -> Vec<Option<Rect>> {
    let mut out = base.to_vec();
    for (index, item) in page.items.iter().enumerate() {
        if let Item::Stroke {
            path,
            stroke,
            transform,
            ..
        } = item
            && stroke.width == 0.0
        {
            let radius = 0.5 * stroke.miter_limit.max(std::f64::consts::SQRT_2) / scale;
            let bounds = transform
                .transform_rect_bbox(path.bounding_box())
                .inflate(radius, radius);
            out[index] = Some(bounds);
        }
    }
    out
}

fn pixel_difference(a: &[u8], b: &[u8]) -> (usize, u8) {
    let mut differing = 0usize;
    let mut max = 0u8;
    for (x, y) in a.iter().zip(b) {
        if x != y {
            differing += 1;
            max = max.max(x.abs_diff(*y));
        }
    }
    (differing, max)
}

fn stroke_shape_key(stroke: &Stroke, transform: &Affine) -> Vec<u64> {
    let mut out = Vec::new();
    out.extend(format!("{stroke:?}").bytes().map(u64::from));
    out.push(0);
    out.extend_from_slice(&transform.as_coeffs().map(f64::to_bits));
    out
}

#[derive(Clone, Copy, Debug)]
enum Variant {
    Full,
    NoGlyphs,
    NoFills,
    NoStrokes,
    OnlyFills,
    OnlyStrokes,
}

impl Variant {
    fn name(self) -> &'static str {
        match self {
            Self::Full => "full",
            Self::NoGlyphs => "no_glyphs",
            Self::NoFills => "no_fills",
            Self::NoStrokes => "no_strokes",
            Self::OnlyFills => "only_fills",
            Self::OnlyStrokes => "only_strokes",
        }
    }
}

fn filter(page: &PageScene, variant: Variant) -> PageScene {
    let keep = |item: &Item| match (variant, item) {
        (Variant::Full, _)
        | (
            _,
            Item::PushClip { .. }
            | Item::PopClip
            | Item::PushGroup { .. }
            | Item::PopGroup
            | Item::PushMask(_)
            | Item::PopMask,
        ) => true,
        (Variant::NoGlyphs, Item::Glyph { .. }) => false,
        (Variant::NoFills, Item::Fill { .. }) => false,
        (Variant::NoStrokes, Item::Stroke { .. }) => false,
        (Variant::OnlyFills, Item::Fill { .. }) => true,
        (Variant::OnlyStrokes, Item::Stroke { .. }) => true,
        (Variant::NoGlyphs | Variant::NoFills | Variant::NoStrokes, _) => true,
        (Variant::OnlyFills | Variant::OnlyStrokes, _) => false,
    };
    PageScene {
        width: page.width,
        height: page.height,
        items: page
            .items
            .iter()
            .filter(|item| keep(item))
            .cloned()
            .collect(),
    }
}

fn measure_whole(
    out: &mut String,
    renderer: &mut GpuRenderer,
    page: &PageScene,
    scale: f64,
    bounds: &[Option<Rect>],
    label: &str,
    repeats: usize,
) {
    renderer.release_textures();
    if let Err(error) = renderer.render_page_with(page, scale, Some(bounds)) {
        write_line(
            out,
            format!(
                "WHOLE scale={scale:.3} variant={label} items={} FAILED {error:#}",
                page.items.len()
            ),
        );
        return;
    }
    let (mut totals, mut scenes, mut encodes, mut waits, mut prepares) =
        (Vec::new(), Vec::new(), Vec::new(), Vec::new(), Vec::new());
    let mut chunks = 0u32;
    let mut allocations = 0u32;
    let mut reuses = 0u32;
    let mut scratch_max = 0u64;
    for _ in 0..repeats {
        let started = Instant::now();
        match renderer.render_page_with(page, scale, Some(bounds)) {
            Ok(_) => {}
            Err(error) => {
                write_line(
                    out,
                    format!("WHOLE scale={scale:.3} variant={label} FAILED {error:#}"),
                );
                return;
            }
        }
        let total = started.elapsed().as_secs_f64() * 1000.0;
        totals.push(total);
        let stats = renderer.chunk_stats();
        let timings = renderer.last_render_timings();
        chunks = stats.chunks;
        allocations = stats.allocations;
        reuses = stats.reuses;
        scratch_max = scratch_max.max(stats.peak_cached_bytes);
        if stats.chunks > 0 {
            let scene_ms = stats.scene_us as f64 / 1000.0;
            let encode_ms = stats.render_us as f64 / 1000.0;
            scenes.push(scene_ms);
            encodes.push(encode_ms);
            waits.push((total - scene_ms - encode_ms).max(0.0));
        } else {
            let prepare_ms = timings.prepare_ns as f64 / 1e6;
            let encode_ms = timings.encode_submit_ns as f64 / 1e6;
            let wait_ms = timings.wait_ns as f64 / 1e6;
            prepares.push(prepare_ms);
            scenes.push(prepare_ms);
            encodes.push(encode_ms);
            waits.push(wait_ms);
        }
    }
    let mut t = totals.clone();
    let total = median(&mut t);
    let scene = if scenes.is_empty() {
        0.0
    } else {
        median(&mut scenes)
    };
    let encode = if encodes.is_empty() {
        0.0
    } else {
        median(&mut encodes)
    };
    let wait = if waits.is_empty() {
        0.0
    } else {
        median(&mut waits)
    };
    let prepare = if prepares.is_empty() {
        0.0
    } else {
        median(&mut prepares)
    };
    write_line(
        out,
        format!(
            "WHOLE scale={scale:.3} variant={label:<11} items={:<6} chunks={chunks} alloc={allocations} reuse={reuses} scratch_peak={:.2}MiB total_ms={total:.2} scene_ms={scene:.2} encode_ms={encode:.2} wait_other_ms={wait:.2} prepare_ms={prepare:.2} samples={totals:.2?}",
            page.items.len(),
            scratch_max as f64 / (1024.0 * 1024.0)
        ),
    );
}

fn all_tiles(width: u32, height: u32) -> Vec<(u32, u32, u32, u32)> {
    let mut tiles = Vec::new();
    let mut y = 0u32;
    while y < height {
        let mut x = 0u32;
        while x < width {
            tiles.push((x, y, 512.min(width - x), 512.min(height - y)));
            x += 512;
        }
        y += 512;
    }
    tiles
}

fn kept(
    page: &PageScene,
    bounds: &[Option<Rect>],
    scale: f64,
    (x, y, w, h): (u32, u32, u32, u32),
) -> (usize, usize) {
    let pad = 2.0 / scale;
    let area = Rect::new(
        f64::from(x) / scale - pad,
        f64::from(y) / scale - pad,
        f64::from(x + w) / scale + pad,
        f64::from(y + h) / scale + pad,
    );
    scene::kept_items_culled(page, area, bounds)
}

fn measure_tile(
    out: &mut String,
    renderer: &mut GpuRenderer,
    page: &PageScene,
    bounds: &[Option<Rect>],
    scale: f64,
    (x, y, w, h): (u32, u32, u32, u32),
    repeats: usize,
) {
    let (items, clips) = kept(page, bounds, scale, (x, y, w, h));
    let mut totals = Vec::new();
    let mut prepares = Vec::new();
    let mut encodes = Vec::new();
    let mut waits = Vec::new();
    let mut last_error = None;
    for _ in 0..repeats {
        let started = Instant::now();
        match renderer.render_tile_with_check_payloads(
            page,
            scale,
            (x, y),
            (w, h),
            Some(bounds),
            &|| true,
            None,
        ) {
            Ok(_) => {
                let total = started.elapsed().as_secs_f64() * 1000.0;
                let timings = renderer.last_render_timings();
                totals.push(total);
                prepares.push(timings.prepare_ns as f64 / 1e6);
                encodes.push(timings.encode_submit_ns as f64 / 1e6);
                waits.push(timings.wait_ns as f64 / 1e6);
            }
            Err(error) => {
                last_error = Some(format!("{error:#}"));
                break;
            }
        }
    }
    if let Some(error) = last_error {
        write_line(
            out,
            format!(
                "TILE scale={scale:.3} xy=({x},{y}) wh={w}x{h} kept_items={items} clips={clips} REJECTED {error}"
            ),
        );
    } else if totals.is_empty() {
        write_line(
            out,
            format!(
                "TILE scale={scale:.3} xy=({x},{y}) wh={w}x{h} kept_items={items} clips={clips} NO_SAMPLE"
            ),
        );
    } else {
        let total = median(&mut totals);
        let prepare = median(&mut prepares);
        let encode = median(&mut encodes);
        let wait = median(&mut waits);
        write_line(
            out,
            format!(
                "TILE scale={scale:.3} xy=({x},{y}) wh={w}x{h} kept_items={items} clips={clips} total_ms={total:.2} prepare_ms={prepare:.2} encode_submit_ms={encode:.2} wait_ms={wait:.2} samples={totals:.2?}"
            ),
        );
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args().skip(1);
    let path = args
        .next()
        .ok_or("usage: d116_vector_zoom_probe <pdf> <page-1-based> [output-file]")?;
    let page_number: usize = args.next().ok_or("page?")?.parse()?;
    let output = args.next();
    let mut out = String::new();

    let bytes = std::fs::read(&path)?;
    let pdf = Pdf::new(bytes).map_err(|error| format!("open PDF: {error:?}"))?;
    let started = Instant::now();
    let (page, skipped) =
        compile_page(&pdf, page_number - 1).map_err(|error| format!("compile page: {error:?}"))?;
    let compile_ms = started.elapsed().as_secs_f64() * 1000.0;
    let started = Instant::now();
    let bounds = page.item_bounds();
    let bounds_ms = started.elapsed().as_secs_f64() * 1000.0;
    let mut renderer = GpuRenderer::new()?;
    write_line(
        &mut out,
        format!(
            "PAGE file={path} page={page_number} (1-based) size={}x{} items={} skipped={skipped} compile_ms={compile_ms:.2} bounds_ms={bounds_ms:.2} gpu={}",
            page.width,
            page.height,
            page.items.len(),
            renderer.adapter().name
        ),
    );
    census(&mut out, &page);

    for (scale, repeats) in [(1.0, 5usize), (1.31, 5), (2.0, 5), (3.0, 3), (4.0, 3)] {
        measure_whole(
            &mut out,
            &mut renderer,
            &page,
            scale,
            &bounds,
            "full",
            repeats,
        );
    }
    for (scale, repeats) in [(1.0, 5usize), (1.31, 3), (2.0, 5), (3.0, 3), (4.0, 3)] {
        let patched = hairline_bounds(&page, &bounds, scale);
        measure_whole(
            &mut out,
            &mut renderer,
            &page,
            scale,
            &patched,
            "hairline",
            repeats,
        );
    }
    for scale in [1.0f64, 2.0, 4.0] {
        let patched = hairline_bounds(&page, &bounds, scale);
        renderer.release_textures();
        let original = renderer.render_page_with(&page, scale, Some(&bounds))?;
        let original_pixels = renderer.read_pixels(&original)?;
        let alternate = renderer.render_page_with(&page, scale, Some(&patched))?;
        let alternate_pixels = renderer.read_pixels(&alternate)?;
        let (differing, max) = pixel_difference(&original_pixels, &alternate_pixels);
        write_line(
            &mut out,
            format!(
                "HAIRLINE_PARITY scale={scale:.3} channels={} differing={differing} max_diff={max}",
                original_pixels.len()
            ),
        );
    }
    for variant in [
        Variant::NoGlyphs,
        Variant::NoFills,
        Variant::NoStrokes,
        Variant::OnlyFills,
        Variant::OnlyStrokes,
    ] {
        let filtered = filter(&page, variant);
        let started = Instant::now();
        let filtered_bounds = filtered.item_bounds();
        let build_ms = started.elapsed().as_secs_f64() * 1000.0;
        write_line(
            &mut out,
            format!(
                "VARIANT {} items={} filtered_bounds_ms={build_ms:.2}",
                variant.name(),
                filtered.items.len()
            ),
        );
        for scale in [1.0f64, 2.0] {
            measure_whole(
                &mut out,
                &mut renderer,
                &filtered,
                scale,
                &filtered_bounds,
                variant.name(),
                3,
            );
        }
    }

    for scale in [2.0f64, 2.5, 3.0, 4.0, 6.0, 8.0, 10.667] {
        let width = (f64::from(page.width) * scale).ceil() as u32;
        let height = (f64::from(page.height) * scale).ceil() as u32;
        let tiles = all_tiles(width, height);
        let mut ranked: Vec<((u32, u32, u32, u32), (usize, usize))> = tiles
            .iter()
            .map(|tile| (*tile, kept(&page, &bounds, scale, *tile)))
            .collect();
        ranked.sort_unstable_by(|a, b| b.1.0.cmp(&a.1.0).then_with(|| b.1.1.cmp(&a.1.1)));
        let center = (
            ((f64::from(page.width) * 0.5 * scale) as u32) / 512 * 512,
            ((f64::from(page.height) * 0.5 * scale) as u32) / 512 * 512,
            512u32,
            512u32,
        );
        let center_rect = center;
        let mut selected: Vec<(u32, u32, u32, u32)> = Vec::new();
        for (tile, _) in ranked.iter().take(4) {
            if !selected.contains(tile) {
                selected.push(*tile);
            }
        }
        let center_clipped = (
            center_rect.0.min(width.saturating_sub(1)),
            center_rect.1.min(height.saturating_sub(1)),
            512.min(width.saturating_sub(center_rect.0)),
            512.min(height.saturating_sub(center_rect.1)),
        );
        if center_clipped.2 > 0 && center_clipped.3 > 0 && !selected.contains(&center_clipped) {
            selected.push(center_clipped);
        }
        let sparse = ranked.last().map(|entry| entry.0).unwrap_or((0, 0, 0, 0));
        if sparse.2 > 0 && sparse.3 > 0 && !selected.contains(&sparse) {
            selected.push(sparse);
        }
        let max_kept = ranked.first().map(|entry| entry.1).unwrap_or((0, 0));
        let rejected_whole_tiles = ranked.iter().filter(|entry| entry.1.0 > 30_000).count();
        let required = ranked.iter().filter(|entry| entry.1.0 > 50_000).count();
        write_line(
            &mut out,
            format!(
                "TILE_GRID scale={scale:.3} device={width}x{height} tiles={} max_kept_items={} max_clips={} tiles_over_tile_limit_30000={rejected_whole_tiles} tiles_over_chunk_limit_50000={required}",
                tiles.len(),
                max_kept.0,
                max_kept.1
            ),
        );
        let patched = hairline_bounds(&page, &bounds, scale);
        let mut patched_ranked: Vec<((u32, u32, u32, u32), (usize, usize))> = tiles
            .iter()
            .map(|tile| (*tile, kept(&page, &patched, scale, *tile)))
            .collect();
        patched_ranked.sort_unstable_by(|a, b| b.1.0.cmp(&a.1.0).then_with(|| b.1.1.cmp(&a.1.1)));
        let patched_max = patched_ranked
            .first()
            .map(|entry| entry.1)
            .unwrap_or((0, 0));
        let patched_over_tile = patched_ranked
            .iter()
            .filter(|entry| entry.1.0 > 30_000)
            .count();
        let patched_over_chunk = patched_ranked
            .iter()
            .filter(|entry| entry.1.0 > 50_000)
            .count();
        write_line(
            &mut out,
            format!(
                "TILE_GRID_HAIRLINE_SCALED scale={scale:.3} max_kept_items={} max_clips={} tiles_over_tile_limit_30000={patched_over_tile} tiles_over_chunk_limit_50000={patched_over_chunk}",
                patched_max.0, patched_max.1
            ),
        );
        if let Some((tile, _)) = patched_ranked.first() {
            measure_tile(&mut out, &mut renderer, &page, &patched, scale, *tile, 3);
        }
        for tile in selected {
            measure_tile(&mut out, &mut renderer, &page, &bounds, scale, tile, 3);
        }
    }

    if let Some(output) = output {
        std::fs::write(output, out)?;
    }
    Ok(())
}
