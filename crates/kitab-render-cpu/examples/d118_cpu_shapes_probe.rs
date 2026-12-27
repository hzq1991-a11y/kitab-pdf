//! D118 diagnostic: count fill paints and exact axis-aligned rectangle paths
//! that can use vello_cpu's `fill_rect` fast path instead of general fills.
//!
//! ```text
//! d118_cpu_shapes_probe <pdf> <page-1-based> [output-file]
//! ```
use kitab_pdf_scene::hayro_syntax::Pdf;
use kitab_pdf_scene::kurbo::{PathEl, Rect};
use kitab_pdf_scene::{Item, PageScene, Paint, device::compile_page};

fn rect_from_path(path: &kitab_pdf_scene::kurbo::BezPath) -> Option<Rect> {
    let elements = path.elements();
    let (points, closed) = match elements {
        [
            PathEl::MoveTo(a),
            PathEl::LineTo(b),
            PathEl::LineTo(c),
            PathEl::LineTo(d),
            PathEl::ClosePath,
        ] => ([*a, *b, *c, *d], true),
        [
            PathEl::MoveTo(a),
            PathEl::LineTo(b),
            PathEl::LineTo(c),
            PathEl::LineTo(d),
        ] => ([*a, *b, *c, *d], false),
        [
            PathEl::MoveTo(a),
            PathEl::LineTo(b),
            PathEl::LineTo(c),
            PathEl::LineTo(d),
            PathEl::LineTo(e),
        ] => {
            if *e != *a {
                return None;
            }
            ([*a, *b, *c, *d], true)
        }
        _ => return None,
    };
    let _ = closed;
    let [a, b, c, d] = points;
    // All four edges must be horizontal or vertical, alternating direction.
    let horizontal = |p: kitab_pdf_scene::kurbo::Point, q: kitab_pdf_scene::kurbo::Point| {
        p.y == q.y && p.x != q.x
    };
    let vertical = |p: kitab_pdf_scene::kurbo::Point, q: kitab_pdf_scene::kurbo::Point| {
        p.x == q.x && p.y != q.y
    };
    let ok = (horizontal(a, b) && vertical(b, c) && horizontal(c, d) && vertical(d, a))
        || (vertical(a, b) && horizontal(b, c) && vertical(c, d) && horizontal(d, a));
    if !ok {
        return None;
    }
    let xs = [a.x, b.x, c.x, d.x];
    let ys = [a.y, b.y, c.y, d.y];
    let min_x = xs.iter().copied().fold(f64::INFINITY, f64::min);
    let max_x = xs.iter().copied().fold(f64::NEG_INFINITY, f64::max);
    let min_y = ys.iter().copied().fold(f64::INFINITY, f64::min);
    let max_y = ys.iter().copied().fold(f64::NEG_INFINITY, f64::max);
    let area = (max_x - min_x) * (max_y - min_y);
    (area > 0.0 && area.is_finite()).then(|| Rect::new(min_x, min_y, max_x, max_y))
}

fn census(page: &PageScene) -> String {
    let (mut fills, mut strokes, mut glyphs, mut images) = (0usize, 0usize, 0usize, 0usize);
    let (mut fill_solid, mut fill_gradient, mut fill_image_paint) = (0usize, 0usize, 0usize);
    let (
        mut rects_any,
        mut rects_solid,
        mut rects_gradient,
        mut rects_rule_nonzero,
        mut rects_rule_evenodd,
    ) = (0usize, 0usize, 0usize, 0usize, 0usize);
    let (mut rects_no_close, mut rects_explicit_close_line, mut rects_closed) =
        (0usize, 0usize, 0usize);
    let (mut four_line_other, mut small_paths) = (0usize, 0usize);
    for item in &page.items {
        match item {
            Item::Fill { path, paint, rule } => {
                fills += 1;
                match paint {
                    Paint::Solid(_) => fill_solid += 1,
                    Paint::Gradient(_) => fill_gradient += 1,
                    Paint::Image { .. } => fill_image_paint += 1,
                }
                let elements = path.elements();
                if elements.len() == 5 {
                    if let [
                        PathEl::MoveTo(_),
                        PathEl::LineTo(_),
                        PathEl::LineTo(_),
                        PathEl::LineTo(_),
                        PathEl::ClosePath,
                    ] = elements
                    {
                        rects_closed += 1;
                    }
                }
                if let Some(_rect) = rect_from_path(path) {
                    rects_any += 1;
                    match paint {
                        Paint::Solid(_) => rects_solid += 1,
                        Paint::Gradient(_) => rects_gradient += 1,
                        Paint::Image { .. } => {}
                    }
                    match rule {
                        kitab_pdf_scene::FillRule::NonZero => rects_rule_nonzero += 1,
                        kitab_pdf_scene::FillRule::EvenOdd => rects_rule_evenodd += 1,
                    }
                    let closed = matches!(path.elements().last(), Some(PathEl::ClosePath));
                    if !closed {
                        rects_no_close += 1;
                    } else if path.elements().len() == 5 {
                        rects_closed += 0;
                    } else {
                        rects_explicit_close_line += 1;
                    }
                } else {
                    if elements.len() == 5 {
                        rects_closed += 0;
                    }
                    if matches!(elements.last(), Some(PathEl::ClosePath))
                        && elements.len() == 6
                        && matches!(elements[1], PathEl::LineTo(_))
                        && matches!(elements[2], PathEl::LineTo(_))
                        && matches!(elements[3], PathEl::LineTo(_))
                        && matches!(elements[4], PathEl::LineTo(_))
                    {
                        four_line_other += 1;
                    }
                    if elements.len() <= 6 {
                        small_paths += 1;
                    }
                }
            }
            Item::Stroke { .. } => strokes += 1,
            Item::Glyph { .. } => glyphs += 1,
            Item::Image { .. } => images += 1,
            _ => {}
        }
    }
    format!(
        "items={} fills={fills} strokes={strokes} glyphs={glyphs} images={images}\n\
         PAINT fills_solid={fill_solid} fills_gradient={fill_gradient} fills_image_paint={fill_image_paint}\n\
         RECTS any={rects_any} solid={rects_solid} gradient={rects_gradient} rule_nonzero={rects_rule_nonzero} rule_evenodd={rects_rule_evenodd} no_close={rects_no_close} explicit_close_line={rects_explicit_close_line}\n\
         PATH5 closed_rect_candidates={rects_closed} other_four_line_5elem={four_line_other} small_le6={small_paths}",
        page.items.len(),
        fills = fills,
        strokes = strokes,
        glyphs = glyphs,
        images = images,
        fill_solid = fill_solid,
        fill_gradient = fill_gradient,
        fill_image_paint = fill_image_paint,
        rects_any = rects_any,
        rects_solid = rects_solid,
        rects_gradient = rects_gradient,
        rects_rule_nonzero = rects_rule_nonzero,
        rects_rule_evenodd = rects_rule_evenodd,
        rects_no_close = rects_no_close,
        rects_explicit_close_line = rects_explicit_close_line,
        rects_closed = rects_closed,
        four_line_other = four_line_other,
        small_paths = small_paths,
    )
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args().skip(1);
    let pdf_path = args
        .next()
        .ok_or("usage: d118_cpu_shapes_probe <pdf> <page-1-based> [out]")?;
    let page_number: usize = args.next().ok_or("page?")?.parse()?;
    let output = args.next();
    let pdf = Pdf::new(std::fs::read(&pdf_path)?)
        .map_err(|error| format!("pdf open failed: {error:?}"))?;
    let page_index = page_number.checked_sub(1).ok_or("page must be 1-based")?;
    let compiled = compile_page(&pdf, page_index)?.0;
    let text = format!(
        "D118 CPU SHAPES file={pdf_path} page={page_number}\n{}",
        census(&compiled)
    );
    println!("{text}");
    if let Some(path) = output {
        std::fs::write(path, format!("{text}\n"))?;
    }
    Ok(())
}
