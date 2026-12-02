//! Probe: how do the two rasterizers blend *partial coverage*?
//!
//! A black rectangle whose edges fall on half pixels covers each edge column by
//! exactly 50 %. On a white background, blending the coverage in sRGB space
//! gives ~128, blending it in linear light gives ~188. Reading those columns
//! from both renderers tells which space each one composites in, which is the
//! mechanism behind the glyph-edge differences in `examples/diff.rs`.
//!
//! ```text
//! cargo run --release -p kitab-render-gpu --example edge_probe
//! ```

use kitab_pdf_scene::{Color, FillRule, Item, PageScene};
use kitab_render_cpu::native::{SceneOptions, render_scene};
use kitab_render_gpu::GpuRenderer;
use vello::kurbo::{BezPath, Rect, Shape};

fn page() -> PageScene {
    let mut rect = BezPath::new();
    // Half-pixel edges: the columns at x == 10 and x == 9 get 50 % coverage.
    rect.extend(Rect::new(10.5, 10.5, 100.5, 60.5).path_elements(0.1));
    PageScene {
        width: 120.0,
        height: 80.0,
        items: vec![Item::Fill {
            path: rect,
            paint: kitab_pdf_scene::Paint::Solid(Color::from_rgba8(0, 0, 0, 255)),
            rule: FillRule::NonZero,
        }],
    }
}

fn main() -> anyhow::Result<()> {
    let page = page();
    let mut renderer = GpuRenderer::new()?;
    let (width, _, gpu) = renderer.render_page_pixels(&page, 1.0)?;
    let cpu = render_scene(
        &page,
        &SceneOptions {
            scale: 1.0,
            white_background: true,
        },
    );
    let cpu = cpu.data_as_u8_slice();
    let at = |pixels: &[u8], x: u32, y: u32| pixels[((y * width + x) * 4) as usize];

    println!("column samples on the row y = 30 (black = 0, white = 255):");
    for x in 8..=13 {
        println!(
            "  x={x:<3} cpu={:<4} gpu={:<4}",
            at(cpu, x, 30),
            at(&gpu, x, 30)
        );
    }
    println!(
        "interior x=50: cpu={} gpu={}",
        at(cpu, 50, 30),
        at(&gpu, 50, 30)
    );
    println!(
        "outside x=110: cpu={} gpu={}",
        at(cpu, 110, 30),
        at(&gpu, 110, 30)
    );
    println!();
    println!("sRGB-space 50% coverage would be 128; linear-light 50% coverage is 188.");

    // Curvature: a tiny circle is all "curved edge" and a big one is almost all
    // flat, so comparing the two isolates how finely each backend flattens curves.
    for radius in [3.0f64, 6.0, 12.0, 50.0] {
        let circle = PageScene {
            width: 120.0,
            height: 120.0,
            items: vec![Item::Fill {
                path: circle_path(60.0, 60.0, radius),
                paint: kitab_pdf_scene::Paint::Solid(Color::from_rgba8(0, 0, 0, 255)),
                rule: FillRule::NonZero,
            }],
        };
        let (width, height, gpu) = renderer.render_page_pixels(&circle, 1.0)?;
        let cpu = render_scene(
            &circle,
            &SceneOptions {
                scale: 1.0,
                white_background: true,
            },
        );
        let cpu = cpu.data_as_u8_slice();
        let total = u64::from(width) * u64::from(height);
        let (mut sum, mut over2, mut max) = (0u64, 0u64, 0u8);
        for pixel in 0..total as usize {
            let mut pixel_max = 0u8;
            for channel in 0..3 {
                let difference = cpu[pixel * 4 + channel].abs_diff(gpu[pixel * 4 + channel]);
                pixel_max = pixel_max.max(difference);
                sum += u64::from(difference);
            }
            max = max.max(pixel_max);
            if pixel_max > 2 {
                over2 += 1;
            }
        }
        println!(
            "circle r={radius:<4} mean_abs={:.3} over2={:.3}% max={max}",
            sum as f64 / (total.max(1) * 3) as f64,
            100.0 * over2 as f64 / total.max(1) as f64
        );
    }
    Ok(())
}

fn circle_path(cx: f64, cy: f64, radius: f64) -> BezPath {
    use vello::kurbo::Circle;
    let mut path = BezPath::new();
    path.extend(Circle::new((cx, cy), radius).path_elements(0.05));
    path
}
