// Dump a page's extracted characters and their boxes, for selection debugging.
// Usage: cargo run --release -p kitab-pdf-scene --example dump_chars -- FILE PAGE

use kitab_pdf_scene::hayro_syntax::Pdf;
use kitab_pdf_scene::text::extract_text;

fn main() {
    let mut args = std::env::args().skip(1);
    let path = args.next().expect("pdf path");
    let page: usize = args.next().unwrap_or_else(|| "0".into()).parse().unwrap();
    let data = std::fs::read(&path).expect("read pdf");
    let pdf = Pdf::new(data).expect("parse pdf");
    let p = pdf.pages().get(page).expect("page");
    let (w, h) = p.render_dimensions();
    let (cw, ch) = p.base_dimensions();
    println!(
        "page={page} rotation={:?} render={w}x{h} base={cw}x{ch} crop={:?}",
        p.rotation(),
        p.intersected_crop_box()
    );
    let mut chars = extract_text(&pdf, page).expect("text");
    chars.sort_by(|a, b| a.line.cmp(&b.line).then(a.x.total_cmp(&b.x)));
    let n = chars.len();
    println!("chars={n}");
    let mut zero_w = 0;
    let mut zero_h = 0;
    let mut outside = 0;
    let mut minx = f32::MAX;
    let mut maxx = f32::MIN;
    let mut miny = f32::MAX;
    let mut maxy = f32::MIN;
    for c in &chars {
        if c.w <= 0.0 {
            zero_w += 1;
        }
        if c.h <= 0.0 {
            zero_h += 1;
        }
        if c.x < -1.0 || c.y < -1.0 || c.x + c.w > w + 1.0 || c.y + c.h > h + 1.0 {
            outside += 1;
        }
        minx = minx.min(c.x);
        maxx = maxx.max(c.x + c.w);
        miny = miny.min(c.y);
        maxy = maxy.max(c.y + c.h);
    }
    println!(
        "zero_w={zero_w} zero_h={zero_h} outside={outside} bbox=({minx:.1},{miny:.1})-({maxx:.1},{maxy:.1})"
    );
    for c in chars.iter().take(12) {
        println!(
            "  {:?} line={} x={:.2} y={:.2} w={:.2} h={:.2}",
            c.ch, c.line, c.x, c.y, c.w, c.h
        );
    }
    // The selection-highlight union for the first 80 characters.
    if !chars.is_empty() {
        let b = &chars[..chars.len().min(80)];
        let x0 = b.iter().map(|c| c.x).fold(f32::MAX, f32::min);
        let y0 = b.iter().map(|c| c.y).fold(f32::MAX, f32::min);
        let x1 = b.iter().map(|c| c.x + c.w).fold(f32::MIN, f32::max);
        let y1 = b.iter().map(|c| c.y + c.h).fold(f32::MIN, f32::max);
        println!(
            "union(first 80) = ({x0:.2},{y0:.2}) {}x{}",
            x1 - x0,
            y1 - y0
        );
    }
}
