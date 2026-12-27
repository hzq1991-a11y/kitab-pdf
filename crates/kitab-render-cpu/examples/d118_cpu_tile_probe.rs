//! D118 diagnostic: planned item counts for the sampled 512px tiles that the
//! engine probe times, to choose a safe parallel-tile work threshold.
//!
//! ```text
//! d118_cpu_tile_probe <pdf> <page-1-based> [out]
//! ```
use kitab_pdf_scene::hayro_syntax::Pdf;
use kitab_pdf_scene::kurbo::{Affine, Rect};
use kitab_pdf_scene::{PageScene, SceneIndex, device::compile_page};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args().skip(1);
    let pdf_path = args
        .next()
        .ok_or("usage: d118_cpu_tile_probe <pdf> <page-1-based> [out]")?;
    let page_number: usize = args.next().ok_or("page?")?.parse()?;
    let output = args.next();
    let pdf = Pdf::new(std::fs::read(&pdf_path)?)
        .map_err(|error| format!("pdf open failed: {error:?}"))?;
    let page_index = page_number.checked_sub(1).ok_or("page must be 1-based")?;
    let page: PageScene = compile_page(&pdf, page_index)?.0;
    let index = SceneIndex::new(&page);
    let sample_points: &[(f32, f32)] = &[
        (128.0, 384.0),
        (180.0, 350.0),
        (210.0, 300.0),
        (256.0, 320.0),
        (306.0, 396.0),
    ];
    let mut lines = vec![format!(
        "D118 CPU TILE PLAN file={pdf_path} page={page_number} items={} index_valid={}",
        page.items.len(),
        index.is_valid()
    )];
    for scale in [2.0f32, 2.5, 3.0, 4.0, 6.0, 8.0, 10.667] {
        let width = (f64::from(page.width) * f64::from(scale)).ceil() as u32;
        let height = (f64::from(page.height) * f64::from(scale)).ceil() as u32;
        let mut tiles: Vec<(u32, u32, u32, u32)> = Vec::new();
        for &(x, y) in sample_points {
            let tx = (((x * scale) / 512.0).floor() as u32) * 512;
            let ty = (((y * scale) / 512.0).floor() as u32) * 512;
            if tx >= width || ty >= height {
                continue;
            }
            let tile = (tx, ty, 512.min(width - tx), 512.min(height - ty));
            if !tiles.contains(&tile) {
                tiles.push(tile);
            }
        }
        for (tx, ty, tw, th) in tiles {
            let base = Affine::scale(f64::from(scale))
                * Affine::translate((
                    -f64::from(tx) / f64::from(scale),
                    -f64::from(ty) / f64::from(scale),
                ));
            let inverse = base.inverse();
            let device = Rect::new(-2.0, -2.0, f64::from(tw) + 2.0, f64::from(th) + 2.0);
            let area = inverse.transform_rect_bbox(device);
            let planned = index.plan(&page, area);
            let planned_len = planned.as_ref().map_or(usize::MAX, |items| items.len());
            let planned_desc = if planned.is_some() {
                planned_len.to_string()
            } else {
                "None".to_string()
            };
            let px = u64::from(tw) * u64::from(th);
            lines.push(format!(
                "TILE scale={scale:.3} xy=({tx},{ty}) wh={tw}x{th} px={px} planned_items={planned_desc} page_items={}",
                page.items.len()
            ));
        }
    }
    let text = lines.join("\n");
    println!("{text}");
    if let Some(path) = output {
        std::fs::write(path, format!("{text}\n"))?;
    }
    Ok(())
}
