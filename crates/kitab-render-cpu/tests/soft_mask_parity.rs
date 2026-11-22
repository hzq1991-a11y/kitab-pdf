//! PDF-level soft masks: our pipeline against `hayro`'s own rasterizer.
//!
//! The fixtures matter. A soft mask is only honoured when the mask form has its own
//! `/Group << /S /Transparency /CS ... >>`: `hayro` reads the mask colour space from that
//! group, and without it the whole `/SMask` entry parses to `None` and the reference
//! renderer silently draws the page unmasked.

use kitab_pdf_scene::device::compile_page;
use kitab_pdf_scene::hayro_syntax::Pdf;
use kitab_render_cpu::native::{SceneOptions, render_scene};
use std::path::{Path, PathBuf};

fn fixture(name: &str) -> Option<PathBuf> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../../spike/fixtures")
        .join(name);
    path.is_file().then_some(path)
}

fn parity(name: &str) -> Option<(f64, Vec<u8>, u16, u16)> {
    let path = fixture(name)?;
    let bytes = std::fs::read(&path).unwrap();
    let pdf = Pdf::new(bytes).unwrap();
    let (scene, _skipped) = compile_page(&pdf, 0).unwrap();
    let ours = render_scene(
        &scene,
        &SceneOptions {
            scale: 1.0,
            white_background: true,
        },
    );

    let cache = hayro::RenderCache::new();
    let page = pdf.pages().first()?;
    let reference = hayro::render(
        page,
        &cache,
        &hayro::hayro_interpret::InterpreterSettings::default(),
        &hayro::RenderSettings::default(),
        &hayro::PixmapSettings {
            x_scale: 1.0,
            y_scale: 1.0,
            bg_color: hayro::vello_cpu::peniko::Color::WHITE,
        },
    );

    let (width, height) = (
        reference.width().min(ours.width()),
        reference.height().min(ours.height()),
    );
    let ours_data = ours.data_as_u8_slice();
    let reference_data = reference.data_as_u8_slice();
    let (ours_stride, reference_stride) = (
        usize::from(ours.width()) * 4,
        usize::from(reference.width()) * 4,
    );
    let mut sum = 0.0;
    let mut count = 0.0;
    for row in 0..usize::from(height) {
        for column in 0..usize::from(width) {
            let a = row * ours_stride + column * 4;
            let b = row * reference_stride + column * 4;
            for channel in 0..3 {
                sum += (f64::from(ours_data[a + channel]) - f64::from(reference_data[b + channel]))
                    .abs();
            }
            count += 3.0;
        }
    }
    Some((sum / count, ours_data.to_vec(), width, height))
}

fn pixel(data: &[u8], width: u16, x: usize, y: usize) -> [u8; 3] {
    let offset = (y * usize::from(width) + x) * 4;
    [data[offset], data[offset + 1], data[offset + 2]]
}

#[test]
fn luminosity_mask_matches_hayro() {
    let Some((mean, data, width, height)) = parity("smask-luminosity.pdf") else {
        return;
    };
    assert!(
        mean < 0.5,
        "luminosity mask differs from hayro by {mean:.2}"
    );
    // Black mask on the left cancels the red page; white on the right keeps it.
    let left = pixel(&data, width, 20, usize::from(height) / 2);
    let right = pixel(&data, width, 380, usize::from(height) / 2);
    assert!(
        left[0] > 240 && left[1] > 240,
        "masked half should stay white, got {left:?}"
    );
    assert!(
        right[0] > 240 && right[1] < 40,
        "unmasked half should be red, got {right:?}"
    );
}

#[test]
fn alpha_mask_matches_hayro() {
    let Some((mean, data, width, height)) = parity("smask-alpha.pdf") else {
        return;
    };
    assert!(mean < 0.5, "alpha mask differs from hayro by {mean:.2}");
    // The mask paints an opaque red rect on the left: coverage 1 keeps the page, 0 hides it.
    let left = pixel(&data, width, 20, usize::from(height) / 2);
    let right = pixel(&data, width, 380, usize::from(height) / 2);
    assert!(
        left[0] > 240 && left[1] < 40,
        "covered half should be red, got {left:?}"
    );
    assert!(
        right[0] > 240 && right[1] > 240,
        "uncovered half should stay white, got {right:?}"
    );
}
