//! Cancellation checkpoints are stages, not timings or callback counts.
use super::*;
use kitab_pdf_scene::{Color, FillRule, Item, Paint};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use vello::kurbo::Shape;

fn small_page() -> PageScene {
    PageScene {
        width: 129.0,
        height: 131.0,
        items: vec![Item::Fill {
            path: Rect::new(8.25, 9.5, 110.75, 120.25).to_path(0.1),
            paint: Paint::Solid(Color::BLACK),
            rule: FillRule::NonZero,
        }],
    }
}

fn dense_page() -> PageScene {
    let mut page = PageScene {
        width: 613.0,
        height: 797.0,
        items: Vec::new(),
    };
    for row in 0..260 {
        for column in 0..200 {
            let x = 18.0 + f64::from(column) * 1.4;
            let y = 20.0 + f64::from(row) * 1.3;
            page.items.push(Item::Fill {
                path: Rect::new(x, y, x + 0.9, y + 0.9).to_path(0.1),
                paint: Paint::Solid(Color::BLACK),
                rule: FillRule::NonZero,
            });
        }
    }
    page
}

fn cancel_at(renderer: &mut GpuRenderer, stage: RenderStage) -> Arc<AtomicBool> {
    let current = Arc::new(AtomicBool::new(true));
    let flag = Arc::clone(&current);
    renderer.checkpoint = Some(Box::new(move |reached| {
        if reached == stage {
            flag.store(false, Ordering::Release);
        }
    }));
    current
}

fn cancelled<T>(result: Result<T>) {
    let error = match result {
        Ok(_) => panic!("cancelled request succeeded"),
        Err(error) => error,
    };
    assert!(
        error.context("caller context").is::<RenderCancelled>(),
        "cancellation lost its type"
    );
}

#[test]
fn unwanted_requests_allocate_no_pages_in_every_output_path() {
    let mut renderer = GpuRenderer::new().expect("Direct3D 12 adapter");
    let page = small_page();
    let bounds = page.item_bounds();
    cancelled(renderer.render_page_with_check(&page, 1.0, Some(&bounds), &|| false));
    cancelled(renderer.render_tile_with_check(
        &page,
        1.0,
        (0, 0),
        (65, 67),
        Some(&bounds),
        &|| false,
    ));
    cancelled(renderer.render_page_masked_with_contrast_check(
        &page,
        1.0,
        MaskTint {
            ink: [0.0; 3],
            paper: [1.0; 3],
        },
        1.0,
        1.0,
        &|| false,
    ));
    assert_eq!(renderer.page_count(), 0);
    assert_eq!(renderer.texture_bytes(), 0);
    assert!(renderer.mask_scratch.is_none());
    assert_eq!(renderer.readbacks(), 0);
    renderer
        .render_page(&page, 1.0)
        .expect("recovery after cancellation");
    assert_eq!(renderer.page_count(), 1);
}

#[test]
fn whole_page_and_tile_cancel_after_gpu_wait_without_publishing() {
    let mut renderer = GpuRenderer::new().expect("Direct3D 12 adapter");
    let page = small_page();
    let bounds = page.item_bounds();
    let original = renderer.render_page(&page, 1.0).unwrap();
    let pixels = renderer.read_pixels(&original).unwrap();
    let bytes = renderer.texture_bytes();
    for tiled in [false, true] {
        let current = cancel_at(&mut renderer, RenderStage::PageComplete);
        let check = || current.load(Ordering::Acquire);
        if tiled {
            cancelled(renderer.render_tile_with_check(
                &page,
                1.31,
                (5, 7),
                (65, 67),
                Some(&bounds),
                &check,
            ));
        } else {
            cancelled(renderer.render_page_with_check(&page, 1.31, Some(&bounds), &check));
        }
        assert!(
            !current.load(Ordering::Acquire),
            "completion checkpoint was not reached"
        );
        assert_eq!(renderer.page_count(), 1);
        assert_eq!(renderer.texture_bytes(), bytes);
        assert_eq!(renderer.read_pixels(&original).unwrap(), pixels);
    }
    renderer.checkpoint = None;
    let tile = renderer
        .render_tile(&page, 1.31, (5, 7), (65, 67), Some(&bounds))
        .unwrap();
    assert!(
        renderer
            .read_pixels(&tile)
            .unwrap()
            .chunks_exact(4)
            .all(|p| p[3] == 255)
    );
}

#[test]
fn submitted_chunks_cancel_without_cache_entry_and_recover_exact_pixels() {
    let mut renderer = GpuRenderer::new().expect("Direct3D 12 adapter");
    let page = dense_page();
    let bounds = page.item_bounds();
    let original = renderer
        .render_page_with(&page, 1.31, Some(&bounds))
        .unwrap();
    let expected_chunks = renderer.chunk_stats().chunks;
    assert!(expected_chunks > 1, "fixture must require recursive chunks");
    let pixels = renderer.read_pixels(&original).unwrap();
    let bytes = renderer.texture_bytes();
    let current = cancel_at(&mut renderer, RenderStage::ChunkSubmitted);
    cancelled(
        renderer.render_page_with_check(&page, 1.31, Some(&bounds), &|| {
            current.load(Ordering::Acquire)
        }),
    );
    assert!(
        !current.load(Ordering::Acquire),
        "a chunk was not submitted"
    );
    assert_eq!(renderer.chunk_stats().chunks, 1);
    assert_eq!(renderer.page_count(), 1);
    assert_eq!(renderer.texture_bytes(), bytes);
    assert_eq!(renderer.read_pixels(&original).unwrap(), pixels);
    renderer.checkpoint = None;
    let recovered = renderer
        .render_page_with(&page, 1.31, Some(&bounds))
        .unwrap();
    let actual = renderer.read_pixels(&recovered).unwrap();
    assert!(actual.iter().zip(&pixels).all(|(a, b)| a.abs_diff(*b) <= 1));
    let current = cancel_at(&mut renderer, RenderStage::PageComplete);
    let count = renderer.page_count();
    cancelled(
        renderer.render_page_with_check(&page, 1.31, Some(&bounds), &|| {
            current.load(Ordering::Acquire)
        }),
    );
    assert!(!current.load(Ordering::Acquire));
    assert_eq!(renderer.page_count(), count);
}

#[test]
fn completed_mask_cancellation_returns_scratch_and_preserves_old_pages() {
    let mut renderer = GpuRenderer::new().expect("Direct3D 12 adapter");
    let page = small_page();
    let tint = MaskTint {
        ink: [0.0; 3],
        paper: [1.0; 3],
    };
    let original = renderer
        .render_page_masked_with_contrast(&page, 1.0, tint, 1.0, 1.0)
        .unwrap();
    let pixels = renderer.read_mask(&original).unwrap();
    let bytes = renderer.texture_bytes();
    let current = cancel_at(&mut renderer, RenderStage::MaskComplete);
    cancelled(
        renderer.render_page_masked_with_contrast_check(&page, 1.0, tint, 1.0, 1.0, &|| {
            current.load(Ordering::Acquire)
        }),
    );
    assert!(!current.load(Ordering::Acquire));
    assert!(renderer.mask_scratch.is_some());
    assert_eq!(renderer.page_count(), 1);
    assert_eq!(renderer.texture_bytes(), bytes);
    assert_eq!(renderer.read_mask(&original).unwrap(), pixels);
    renderer.checkpoint = None;
    let recovered = renderer
        .render_page_masked_with_contrast(&page, 1.0, tint, 1.0, 1.0)
        .unwrap();
    assert_eq!(renderer.read_mask(&recovered).unwrap(), pixels);
}
