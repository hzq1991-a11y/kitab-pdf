//! Regression coverage for recursive whole-page rendering: scratch overwrite,
//! odd chunk dimensions, fractional scales, and published-page ownership.
#![cfg(windows)]

use kitab_pdf_scene::{Color, FillRule, Item, PageScene, Paint};
use kitab_render_cpu::native::{SceneOptions, render_scene};
use kitab_render_gpu::GpuRenderer;
use vello::kurbo::{Rect, Shape};

fn fill(rect: Rect, color: Color) -> Item {
    Item::Fill {
        path: rect.to_path(0.1),
        paint: Paint::Solid(color),
        rule: FillRule::NonZero,
    }
}

fn dense_page(swapped: bool) -> PageScene {
    let mut items = Vec::new();
    // More drawings than the whole-page encoder permits, spread unevenly so
    // recursive branches have different depths and multiple exact dimensions.
    for row in 0..260 {
        for column in 0..200 {
            let x = 18.0 + f64::from(column) * 1.4;
            let y = 20.0 + f64::from(row) * 1.3;
            let color = match (column / 25 + row / 26 + u32::from(swapped)) % 3 {
                0 => Color::from_rgba8(210, 30, 45, 255),
                1 => Color::from_rgba8(25, 155, 65, 255),
                _ => Color::from_rgba8(35, 65, 220, 255),
            };
            items.push(fill(Rect::new(x, y, x + 0.9, y + 0.9), color));
        }
    }
    // These cross split boundaries. In particular, a translucent group must
    // keep the same backdrop in every chunk, including otherwise empty ones.
    items.push(Item::PushGroup {
        alpha: 0.5,
        blend_mode: kitab_pdf_scene::BlendMode::Normal,
    });
    items.push(fill(Rect::new(290.25, 50.5, 610.5, 790.75), Color::BLACK));
    items.push(fill(
        Rect::new(5.25, 390.5, 600.5, 410.75),
        Color::from_rgba8(255, 80, 0, 255),
    ));
    items.push(Item::PopGroup);
    PageScene {
        width: 613.0,
        height: 797.0,
        items,
    }
}

#[test]
fn chunks_preserve_pixels_at_odd_sizes_and_do_not_overwrite_published_pages() {
    let mut renderer = GpuRenderer::new().expect("a Direct3D 12 adapter");
    let page = dense_page(false);
    let bounds = page.item_bounds();
    let mut saved = Vec::new();
    for scale in [1.0, 1.31] {
        let image = renderer
            .render_page_with(&page, scale, Some(&bounds))
            .expect("chunked page");
        assert_eq!(
            renderer.readbacks(),
            saved.len() as u64,
            "the render path read pixels back"
        );
        let pixels = renderer.read_pixels(&image).expect("read chunked page");
        let cpu = render_scene(
            &page,
            &SceneOptions {
                scale,
                white_background: true,
            },
        );
        assert_eq!(pixels.len(), cpu.data_as_u8_slice().len());
        let over_32 = pixels
            .chunks_exact(4)
            .zip(cpu.data_as_u8_slice().chunks_exact(4))
            .filter(|(gpu, cpu)| (0..3).any(|c| gpu[c].abs_diff(cpu[c]) > 32))
            .count();
        let fraction = over_32 as f64 / f64::from(image.width * image.height);
        eprintln!(
            "chunked scale={scale} {}x{}: over32={:.3}%",
            image.width,
            image.height,
            fraction * 100.0
        );
        assert!(
            fraction < 0.01,
            "chunked page disagrees with CPU on {:.3}% of pixels",
            fraction * 100.0
        );
        saved.push((image, pixels));
    }
    let changed = dense_page(true);
    renderer
        .render_page_with(&changed, 1.0, Some(&changed.item_bounds()))
        .expect("different chunked page");
    for (image, expected) in saved {
        assert_eq!(
            renderer.read_pixels(&image).unwrap(),
            expected,
            "scratch reuse overwrote a published page"
        );
    }
    renderer.release_textures();
    assert_eq!(renderer.page_count(), 0);
    assert_eq!(renderer.texture_bytes(), 0);
    // Scratch from the previous request must not be required after releasing
    // textures, and a new request must fully initialize its own output.
    let image = renderer
        .render_page_with(&page, 1.0, Some(&bounds))
        .expect("page after release");
    let pixels = renderer.read_pixels(&image).unwrap();
    assert!(
        pixels.chunks_exact(4).all(|pixel| pixel[3] == 255),
        "uninitialized output pixels"
    );
}
