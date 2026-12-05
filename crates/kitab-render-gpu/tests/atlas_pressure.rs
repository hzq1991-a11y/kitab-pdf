//! Vello must reject incomplete images and recover without poisoning its atlas.
#![cfg(windows)]

use kitab_pdf_scene::{Item, PageScene};
use kitab_render_gpu::GpuRenderer;

fn large_image(color: [u8; 4], x: f32, page_width: f32) -> Item {
    let side = 4097;
    Item::Image {
        width: side,
        height: side,
        rgba: color.repeat((side * side) as usize),
        matrix: [
            page_width / side as f32,
            0.0,
            0.0,
            64.0 / side as f32,
            x,
            0.0,
        ],
    }
}

fn assert_center(renderer: &mut GpuRenderer, page: &PageScene, color: [u8; 4]) {
    let image = renderer.render_page(page, 1.0).expect("complete GPU page");
    let pixels = renderer.read_pixels(&image).unwrap();
    let center = (32 * 64 + 32) * 4;
    assert_eq!(&pixels[center..center + 4], &color);
}

#[test]
fn consecutive_whole_pages_can_replace_the_previous_full_source_image() {
    let mut renderer = GpuRenderer::new().expect("Direct3D 12 adapter");
    let page = PageScene {
        width: 64.0,
        height: 64.0,
        items: vec![large_image([190, 25, 50, 255], 0.0, 64.0)],
    };
    for _ in 0..4 {
        assert_center(&mut renderer, &page, [190, 25, 50, 255]);
    }
}

#[test]
fn an_overfull_current_scene_reports_an_error_and_the_next_page_recovers() {
    let mut renderer = GpuRenderer::new().expect("Direct3D 12 adapter");
    // Two 4097-square sources cannot coexist in an 8192-square atlas. Each
    // source fits on its own, so only checking individual dimensions misses it.
    let page = PageScene {
        width: 64.0,
        height: 64.0,
        items: vec![
            large_image([190, 25, 50, 255], 0.0, 32.0),
            large_image([25, 80, 190, 255], 32.0, 32.0),
        ],
    };
    let error = renderer
        .render_page(&page, 1.0)
        .expect_err("an incomplete white page must not be published");
    assert!(
        format!("{error:#}").contains("Image atlas could not allocate"),
        "{error:#}"
    );
    drop(page);
    let recovered = PageScene {
        width: 64.0,
        height: 64.0,
        items: vec![large_image([25, 80, 190, 255], 0.0, 64.0)],
    };
    assert_center(&mut renderer, &recovered, [25, 80, 190, 255]);
}
