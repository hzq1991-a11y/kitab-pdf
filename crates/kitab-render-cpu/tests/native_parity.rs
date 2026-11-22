//! Parity between the native PDF pipeline and `hayro`'s own rasterizer.
//!
//! The scene compiler has to agree with the reference renderer it is built on; otherwise a
//! difference is a bug on our side, not a rendering style. Thresholds are loose enough to
//! absorb antialiasing (we fill unhinted outlines while hayro may hint) but tight enough to
//! catch a dropped primitive, a wrong matrix or a missing image.

use kitab_render_cpu::native::{SceneOptions, render_scene};
use std::path::Path;

struct Metrics {
    mean_abs: f64,
    over_32: f64,
}

fn compare(fixture: &str, page: usize, scale: f64) -> Option<Metrics> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../../spike/kitab/tests/fixtures/pdf")
        .join(fixture);
    if !path.is_file() {
        eprintln!("skipping {}: fixture missing", path.display());
        return None;
    }
    let bytes = std::fs::read(&path).unwrap();
    let pdf = kitab_pdf_scene::hayro_syntax::Pdf::new(bytes).unwrap();
    let (scene, _skipped) = kitab_pdf_scene::device::compile_page(&pdf, page).unwrap();
    let ours = render_scene(
        &scene,
        &SceneOptions {
            scale,
            white_background: true,
        },
    );

    let cache = hayro::RenderCache::new();
    let pixmap_settings = hayro::PixmapSettings {
        x_scale: scale as f32,
        y_scale: scale as f32,
        bg_color: hayro::vello_cpu::peniko::Color::WHITE,
    };
    let page_ref = pdf.pages().get(page).unwrap();
    let reference = hayro::render(
        page_ref,
        &cache,
        &hayro::hayro_interpret::InterpreterSettings::default(),
        &hayro::RenderSettings::default(),
        &pixmap_settings,
    );

    let (width, height) = (
        reference.width().min(ours.width()),
        reference.height().min(ours.height()),
    );
    let reference_data = reference.data_as_u8_slice();
    let our_data = ours.data_as_u8_slice();
    let reference_stride = usize::from(reference.width()) * 4;
    let our_stride = usize::from(ours.width()) * 4;
    let (mut sum, mut over_32, mut total) = (0u64, 0u64, 0u64);
    for row in 0..usize::from(height) {
        for column in 0..usize::from(width) {
            let a = row * reference_stride + column * 4;
            let b = row * our_stride + column * 4;
            let mut pixel_max = 0i32;
            for channel in 0..3 {
                let difference =
                    i32::from(reference_data[a + channel]) - i32::from(our_data[b + channel]);
                pixel_max = pixel_max.max(difference.abs());
                sum += difference.unsigned_abs() as u64;
            }
            if pixel_max > 32 {
                over_32 += 1;
            }
            total += 1;
        }
    }
    Some(Metrics {
        mean_abs: sum as f64 / (total.max(1) * 3) as f64,
        over_32: 100.0 * over_32 as f64 / total.max(1) as f64,
    })
}

fn assert_parity(fixture: &str, page: usize) {
    let Some(metrics) = compare(fixture, page, 1.0) else {
        return;
    };
    eprintln!(
        "{fixture} page {page}: mean_abs={:.3} over32={:.2}%",
        metrics.mean_abs, metrics.over_32
    );
    assert!(
        metrics.mean_abs < 4.0,
        "{fixture}: mean absolute difference {:.3} is above 4.0",
        metrics.mean_abs
    );
    assert!(
        metrics.over_32 < 3.0,
        "{fixture}: {:.2}% of pixels differ by more than 32 levels",
        metrics.over_32
    );
}

#[test]
fn text_page_matches_hayro() {
    assert_parity("01-text-outline.pdf", 0);
}

#[test]
fn mixed_page_sizes_match_hayro() {
    // Vector-only page: any difference here is a real bug.
    let Some(metrics) = compare("02-mixed-page-sizes.pdf", 0, 1.0) else {
        return;
    };
    assert!(metrics.mean_abs < 0.3, "mean_abs {:.3}", metrics.mean_abs);
    assert!(metrics.over_32 < 0.2, "over32 {:.2}%", metrics.over_32);
}

#[test]
fn rtl_text_matches_hayro() {
    assert_parity("07-unicode-rtl.pdf", 0);
}

#[test]
fn scanned_image_matches_hayro() {
    assert_parity("10-scanned-and-images.pdf", 0);
}

#[test]
fn two_page_form_matches_hayro() {
    assert_parity("11-form-two-pages.pdf", 1);
}
