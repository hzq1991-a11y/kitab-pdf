//! D118 diagnostic: write serial (`KITAB_PDF_CPU_THREADS=1`) and default CPU
//! whole-page/tile BGRA buffers for an exact external byte comparison.
//!
//! ```text
//! d118_cpu_parity_probe <pdf> <page-1-based> <out-dir>
//! ```
use std::path::PathBuf;
use std::sync::Arc;

use kitab_pdf_scene::hayro_syntax::Pdf;
use kitab_pdf_scene::kurbo::Affine;
use kitab_pdf_scene::{SceneIndex, device::compile_page};
use kitab_render_cpu::native::{SceneOptions, render_scene, render_with_transform_indexed_cached};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args().skip(1);
    let pdf_path = args
        .next()
        .ok_or("usage: d118_cpu_parity_probe <pdf> <page> <out-dir>")?;
    let page_number: usize = args.next().ok_or("page?")?.parse()?;
    let out_dir = PathBuf::from(args.next().ok_or("out-dir?")?);
    std::fs::create_dir_all(&out_dir)?;
    let pdf = Pdf::new(std::fs::read(&pdf_path)?)
        .map_err(|error| format!("pdf open failed: {error:?}"))?;
    let page_index = page_number.checked_sub(1).ok_or("page must be 1-based")?;
    let compiled = compile_page(&pdf, page_index)?.0;
    let page = Arc::new(compiled);
    let index = SceneIndex::new(&page);
    if !index.is_valid() {
        return Err("scene index invalid".into());
    }
    println!(
        "D118 CPU PARITY file={pdf_path} page={page_number} items={} threads_env={:?}",
        page.items.len(),
        std::env::var("KITAB_PDF_CPU_THREADS").ok()
    );
    for scale in [1.0f64, 1.31, 2.0, 3.0, 4.0] {
        let options = SceneOptions {
            scale,
            white_background: true,
        };
        let pixmap = render_scene(&page, &options);
        let path = out_dir.join(format!("whole-{scale:.3}.bgra"));
        std::fs::write(&path, pixmap.data_as_u8_slice())?;
        println!(
            "CASE whole-{scale:.3} {}x{} bytes={}",
            pixmap.width(),
            pixmap.height(),
            pixmap.data_as_u8_slice().len()
        );
    }
    // Samples chosen to cover documented dense, medium and sparse tiles.
    let cases: &[(f64, u32, u32)] = &[
        (2.0, 0, 512),
        (2.0, 512, 512),
        (3.0, 512, 1024),
        (4.0, 512, 1024),
        (6.0, 1024, 2048),
        (8.0, 1024, 2560),
        (10.667, 1536, 3584),
        (10.667, 2560, 3072),
    ];
    for &(scale, x, y) in cases {
        let width = 512u16;
        let height = 512u16;
        let base = Affine::translate((-f64::from(x), -f64::from(y))) * Affine::scale(scale);
        let options = SceneOptions {
            scale,
            white_background: true,
        };
        let pixmap = render_with_transform_indexed_cached(
            &page, &options, width, height, base, None, &index,
        );
        let path = out_dir.join(format!("tile-{scale:.3}-{x}-{y}.bgra"));
        std::fs::write(&path, pixmap.data_as_u8_slice())?;
        println!(
            "CASE tile-{scale:.3}-{x}-{y} {}x{} bytes={}",
            pixmap.width(),
            pixmap.height(),
            pixmap.data_as_u8_slice().len()
        );
    }
    Ok(())
}
