//! D51 real scan quality/cost evidence. Writes complete rendered PNGs and timings.
use kitab_core::{ImageDecodeQuality, ImageRenderSettings, ImageScaling, RenderRequest};
use kitab_engine_pdf::PdfSceneEngine;
use kitab_ui::engine::DocEngine;
use std::{path::PathBuf, time::Instant};

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let path = PathBuf::from(
        args.get(1)
            .expect("display_quality_probe <pdf> <outdir> [page] [scale]"),
    );
    let out = PathBuf::from(args.get(2).expect("outdir"));
    let page = args.get(3).map_or(1, |v| v.parse().expect("page index"));
    let scale = args.get(4).map_or(1.0, |v| v.parse().expect("scale"));
    println!(
        "Display quality probe: {} page={page} scale={scale}",
        path.display()
    );
    std::fs::create_dir_all(&out).unwrap();
    let mut rows = String::from("mode,width,height,first_ms,warm_ms,checksum\n");
    for (name, decode, scaling) in [
        (
            "auto-bilinear",
            ImageDecodeQuality::Automatic,
            ImageScaling::Bilinear,
        ),
        (
            "high-bilinear",
            ImageDecodeQuality::High,
            ImageScaling::Bilinear,
        ),
        (
            "full-bilinear",
            ImageDecodeQuality::Full,
            ImageScaling::Bilinear,
        ),
        ("full-area", ImageDecodeQuality::Full, ImageScaling::Area),
        (
            "auto-area",
            ImageDecodeQuality::Automatic,
            ImageScaling::Area,
        ),
    ] {
        let engine = PdfSceneEngine::new();
        engine.set_image_render_settings(ImageRenderSettings { decode, scaling });
        let (doc, _) = engine.open(&path, None).expect("open");
        let req = RenderRequest {
            page,
            scale,
            rotation: 0,
            tile: None,
            generation: 0,
        };
        let started = Instant::now();
        let bitmap = engine
            .render(doc, req.clone())
            .expect("render")
            .expect("bitmap");
        let first = started.elapsed().as_secs_f64() * 1000.0;
        let started = Instant::now();
        let again = engine
            .render(doc, req)
            .expect("warm render")
            .expect("bitmap");
        let warm = started.elapsed().as_secs_f64() * 1000.0;
        assert_eq!(bitmap.bgra, again.bgra, "warm output must agree");
        let checksum = bitmap
            .bgra
            .iter()
            .fold(0xcbf29ce484222325u64, |hash, byte| {
                (hash ^ u64::from(*byte)).wrapping_mul(0x100000001b3)
            });
        let mut rgba = bitmap.bgra;
        for pixel in rgba.chunks_exact_mut(4) {
            pixel.swap(0, 2);
        }
        image::save_buffer(
            out.join(format!("{name}.png")),
            &rgba,
            bitmap.width,
            bitmap.height,
            image::ColorType::Rgba8,
        )
        .unwrap();
        rows.push_str(&format!(
            "{name},{},{},{first:.3},{warm:.3},{checksum:016x}\n",
            bitmap.width, bitmap.height
        ));
        println!(
            "{name}: {}x{} first={first:.1}ms warm={warm:.1}ms",
            bitmap.width, bitmap.height
        );
        engine.close(doc);
    }
    std::fs::write(out.join("timings.csv"), rows).unwrap();
}
