//! Why an image setting does or does not change a page: item kinds and image matrices.
use kitab_pdf_scene::device::compile_page_at;
use kitab_pdf_scene::hayro_syntax::Pdf;
use kitab_pdf_scene::{Item, PageScene, Paint};

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let path = &args[1];
    let page: u32 = args.get(2).map_or(0, |v| v.parse().unwrap());
    let bytes = std::fs::read(path).unwrap();
    let pdf = Pdf::new(bytes).unwrap();
    let (scene, skipped, info) = compile_page_at(&pdf, page as usize, 2.0).expect("compile page");
    println!(
        "page {page}: {}x{} pt, {} items, skipped {skipped}, detail {:.1}",
        scene.width,
        scene.height,
        scene.items.len(),
        info.detail
    );
    let mut counts = std::collections::BTreeMap::new();
    for item in &scene.items {
        let key = match item {
            Item::Fill { paint, .. } => format!("Fill({})", paint_name(paint)),
            Item::Stroke { paint, .. } => format!("Stroke({})", paint_name(paint)),
            Item::Glyph { paint, .. } => format!("Glyph({})", paint_name(paint)),
            Item::Image { .. } => "Image".to_string(),
            other => format!("{other:?}")
                .split(' ')
                .next()
                .unwrap_or("?")
                .to_string(),
        };
        *counts.entry(key).or_insert(0usize) += 1;
    }
    for (kind, count) in counts {
        println!("  {kind}: {count}");
    }
    for (i, item) in scene.items.iter().enumerate().take(40) {
        match item {
            Item::Image {
                width,
                height,
                matrix,
                ..
            } => println!(
                "  item {i}: Image {width}x{height} matrix {:?}",
                trim(matrix)
            ),
            Item::PushMask(mask) => println!(
                "  item {i}: PushMask {:?} with {} items",
                mask.kind,
                mask.items.len()
            ),
            _ => {}
        }
    }
    for scale in [0.35f32, 1.0] {
        let filtered = kitab_pdf_scene::sampling::area_scene(&scene, f64::from(scale));
        let mut before = Vec::new();
        let mut after = Vec::new();
        collect(&scene, &mut before);
        collect(&filtered, &mut after);
        println!("  scale {scale}: images {before:?} -> {after:?}");
    }
}

fn paint_name(paint: &Paint) -> &'static str {
    match paint {
        Paint::Solid(_) => "solid",
        Paint::Image { .. } => "image",
        _ => "other",
    }
}

fn collect(scene: &PageScene, out: &mut Vec<(u32, u32)>) {
    for item in &scene.items {
        match item {
            Item::Image { width, height, .. } => out.push((*width, *height)),
            Item::Fill {
                paint: Paint::Image { width, height, .. },
                ..
            } => out.push((*width, *height)),
            Item::PushMask(mask) => collect(
                &PageScene {
                    width: scene.width,
                    height: scene.height,
                    items: mask.items.clone(),
                },
                out,
            ),
            _ => {}
        }
    }
}

fn trim(matrix: &[f32; 6]) -> [f32; 6] {
    let mut out = [0.0; 6];
    for (slot, value) in out.iter_mut().zip(matrix) {
        *slot = (value * 1000.0).round() / 1000.0;
    }
    out
}
