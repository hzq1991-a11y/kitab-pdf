// Scan pages for degenerate character boxes (selection highlights that would not show).
// Usage: cargo run --release -p kitab-pdf-scene --example scan_chars -- FILE [PAGES]

use kitab_pdf_scene::hayro_syntax::Pdf;
use kitab_pdf_scene::text::extract_text;

fn main() {
    let mut args = std::env::args().skip(1);
    let path = args.next().expect("pdf path");
    let pages: usize = args.next().unwrap_or_else(|| "40".into()).parse().unwrap();
    let data = std::fs::read(&path).expect("read pdf");
    let pdf = Pdf::new(data).expect("parse pdf");
    let n = pdf.pages().len().min(pages);
    let name = std::path::Path::new(&path)
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    let mut flagged = 0;
    let mut total_chars = 0usize;
    for page in 0..n {
        let Ok(chars) = extract_text(&pdf, page) else {
            continue;
        };
        if chars.is_empty() {
            continue;
        }
        total_chars += chars.len();
        let flat_w = chars.iter().filter(|c| c.w <= 0.05).count();
        let flat_h = chars.iter().filter(|c| c.h <= 0.05).count();
        let (w, h) = pdf.pages().get(page).unwrap().render_dimensions();
        let outside = chars
            .iter()
            .filter(|c| c.x < -1.0 || c.y < -1.0 || c.x + c.w > w + 1.0 || c.y + c.h > h + 1.0)
            .count();
        if flat_w * 2 > chars.len() || flat_h * 2 > chars.len() || outside * 2 > chars.len() {
            flagged += 1;
            let sample = chars
                .iter()
                .take(5)
                .map(|c| (c.ch, c.w, c.h))
                .collect::<Vec<_>>();
            println!(
                "FLAG page={page} chars={} flat_w={flat_w} flat_h={flat_h} outside={outside} size={w:.0}x{h:.0} sample={sample:?}",
                chars.len()
            );
        }
    }
    println!("{name}: pages={n} chars={total_chars} flagged={flagged}");
}
