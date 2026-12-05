//! Does a coverage page look exactly like the colour page it replaces?
//!
//! The engine hands the window one byte of coverage plus the ink and paper
//! colours when a page is ink on paper (decisions D23). This measures that the
//! reconstruction from those three things is the same picture the colour page
//! held, and that a page with real colour is not turned into a mask.

use std::path::PathBuf;

use kitab_pdf_scene::{PageScene, hayro_syntax::Pdf};
use kitab_render_gpu::{GpuRenderer, MaskTint};

fn fixture(name: &str) -> Option<PathBuf> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    [
        root.join("../../../spike/kitab/tests/fixtures/pdf"),
        root.join("../../../dist/fixtures"),
    ]
    .into_iter()
    .map(|dir| dir.join(name))
    .find(|path| path.exists())
}

use std::path::Path;

fn compile(path: &Path, index: usize) -> PageScene {
    let bytes = std::fs::read(path).expect("fixture");
    let pdf = Pdf::new(bytes).expect("pdf");
    PageScene::compile(&pdf, index).expect("page")
}

#[test]
fn a_text_page_is_exactly_its_coverage() {
    // 07-unicode-rtl is a page of black text on white with no colour anywhere
    // (`mask8_probe` classifies 01-text-outline as colour: it has a coloured
    // marker).
    let Some(path) = fixture("07-unicode-rtl.pdf") else {
        eprintln!("07-unicode-rtl.pdf missing, skipping");
        return;
    };
    let page = compile(&path, 0);
    let ink = page.monochrome_ink().expect("this fixture is ink on paper");
    assert!(ink < 0.1, "the ink should be near black, got {ink}");

    let mut renderer = GpuRenderer::new().expect("a Direct3D 12 adapter");
    let tint = MaskTint {
        ink: [ink; 3],
        paper: [1.0; 3],
    };
    // The colour page is the reference: the mask has to reproduce *it*, not the
    // CPU renderer (whose antialiasing differs from vello's anyway).
    let colour = renderer.render_page(&page, 1.0).expect("the colour page");
    let rgba = renderer.read_pixels(&colour).expect("readback");
    // The mask pass applies the reader's text contrast (D31: gamma 0.65, gain 1.35
    // by default), while the colour page is drawn as-is. Pin the curve here: this
    // test is about the coverage reconstruction, not about the chosen contrast.
    let image = renderer
        .render_page_masked_with_contrast(&page, 1.0, tint, 1.0, 1.0)
        .expect("the mask pass");
    assert_eq!(image.mask, Some(tint));
    let mask = renderer.read_mask(&image).expect("readback");
    assert_eq!(mask.len(), rgba.len() / 4);

    let mut worst = 0u8;
    let mut sum = 0f64;
    let mut over2 = 0usize;
    for (index, coverage) in mask.iter().enumerate() {
        let coverage = f64::from(*coverage) / 255.0;
        let rebuilt = 255.0 - coverage * (255.0 - f64::from(ink) * 255.0);
        // The colour page is RGBA (vello writes sRGB there).
        for channel in 0..3 {
            let original = f64::from(rgba[index * 4 + channel]);
            let delta = (original - rebuilt).abs();
            sum += delta;
            if delta > 2.0 {
                over2 += 1;
            }
            worst = worst.max(delta.round() as u8);
        }
    }
    let values = (mask.len() * 3) as f64;
    let mean = sum / values;
    let over2 = over2 as f64 / values * 100.0;
    println!(
        "{}x{} mask page vs the colour page: mean {mean:.3}, over2 {over2:.3}%, max {worst}",
        image.width, image.height
    );
    assert!(mean < 0.5, "mean {mean} is too far from the colour page");
    assert!(over2 < 0.5, "over2 {over2}% is too much");
    assert!(worst <= 2, "max {worst} is more than rounding");
}

#[test]
fn a_colour_page_stays_colour() {
    let Some(path) = fixture("gradient-test.pdf") else {
        eprintln!("gradient-test.pdf missing, skipping");
        return;
    };
    let page = compile(&path, 0);
    assert!(
        page.monochrome_ink().is_none(),
        "a gradient page must not be treated as ink on paper"
    );
}
