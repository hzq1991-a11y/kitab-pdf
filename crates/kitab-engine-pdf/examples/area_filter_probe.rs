//! Measure uncached Area preparation separately from page compilation and rendering.
use kitab_pdf_scene::{Item, Paint, hayro_syntax::Pdf};
use std::time::Instant;
fn digest(items: &[Item], hash: &mut u64, bytes: &mut usize) {
    fn image(w: u32, h: u32, rgba: &[u8], matrix: &[f32; 6], hash: &mut u64, bytes: &mut usize) {
        *bytes += rgba.len();
        for b in w
            .to_le_bytes()
            .into_iter()
            .chain(h.to_le_bytes())
            .chain(matrix.iter().flat_map(|v| v.to_bits().to_le_bytes()))
            .chain(rgba.iter().copied())
        {
            *hash = (*hash ^ u64::from(b)).wrapping_mul(0x100000001b3);
        }
    }
    for item in items {
        match item {
            Item::Image {
                width,
                height,
                rgba,
                matrix,
            } => image(*width, *height, rgba, matrix, hash, bytes),
            Item::Fill { paint, .. } | Item::Stroke { paint, .. } | Item::Glyph { paint, .. } => {
                if let Paint::Image {
                    width,
                    height,
                    rgba,
                    matrix,
                } = paint
                {
                    image(*width, *height, rgba, matrix, hash, bytes)
                }
            }
            Item::PushMask(mask) => digest(&mask.items, hash, bytes),
            _ => {}
        }
    }
}
fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<_> = std::env::args().collect();
    let path = args.get(1).ok_or("area_filter_probe PDF OUT PAGE SCALE")?;
    let out = args.get(2).ok_or("OUT")?;
    let page: usize = args.get(3).ok_or("PAGE")?.parse()?;
    let scale: f64 = args.get(4).ok_or("SCALE")?.parse()?;
    println!("Area filter probe: {path} page={page} scale={scale}");
    let pdf = Pdf::new(std::fs::read(path)?).map_err(|e| format!("{e:?}"))?;
    let started = Instant::now();
    let (scene, skipped, info) =
        kitab_pdf_scene::device::compile_page_at(&pdf, page, f32::INFINITY)?;
    let compile_ms = started.elapsed().as_secs_f64() * 1000.;
    assert_eq!(skipped, 0);
    let mut rows = Vec::new();
    for index in 0..9 {
        let start = Instant::now();
        let filtered = kitab_pdf_scene::sampling::area_scene(&scene, scale);
        let ms = start.elapsed().as_secs_f64() * 1000.;
        let (mut hash, mut bytes) = (0xcbf29ce484222325u64, 0);
        digest(&filtered.items, &mut hash, &mut bytes);
        rows.push(
            serde_json::json!({"index":index,"ms":ms,"hash":format!("{hash:016x}"),"bytes":bytes}),
        );
    }
    let mut times: Vec<_> = rows[1..]
        .iter()
        .map(|r| r["ms"].as_f64().unwrap())
        .collect();
    times.sort_by(f64::total_cmp);
    let report = serde_json::json!({"path":path,"page":page,"scale":scale,"compile_ms":compile_ms,"source_bytes":info.image_bytes,"first_ms":rows[0]["ms"],"median_ms":times[times.len()/2],"rows":rows});
    std::fs::write(out, serde_json::to_vec_pretty(&report)?)?;
    println!(
        "compile={compile_ms:.3} ms filter_median={} ms",
        report["median_ms"]
    );
    Ok(())
}
