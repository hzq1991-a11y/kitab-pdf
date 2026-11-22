use kitab_render_cpu::native::{SceneOptions, render_scene, render_scene_region};
use std::path::Path;

#[test]
fn tiles_match_the_full_render() {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../../spike/kitab/tests/fixtures/pdf/01-text-outline.pdf");
    if !path.is_file() {
        return;
    }
    let bytes = std::fs::read(&path).unwrap();
    let pdf = kitab_pdf_scene::hayro_syntax::Pdf::new(bytes).unwrap();
    let (scene, _) = kitab_pdf_scene::device::compile_page(&pdf, 0).unwrap();
    let options = SceneOptions {
        scale: 1.0,
        white_background: true,
    };
    let full = render_scene(&scene, &options);
    let full_data = full.data_as_u8_slice();
    let full_stride = usize::from(full.width()) * 4;

    for (x0, y0) in [(0.0f64, 0.0f64), (512.0, 0.0), (0.0, 512.0)] {
        // Tiles are clipped to the page, so the last column is narrower than TILE.
        let x1 = (x0 + 512.0).min(f64::from(scene.width));
        let y1 = (y0 + 512.0).min(f64::from(scene.height));
        let tile = render_scene_region(&scene, &options, (x0, y0, x1, y1));
        let tile_data = tile.data_as_u8_slice();
        let tile_stride = usize::from(tile.width()) * 4;
        let dark = tile_data
            .chunks_exact(4)
            .filter(|pixel| pixel[0] < 200)
            .count();
        eprintln!(
            "tile ({x0},{y0}) {}x{} dark={dark}",
            tile.width(),
            tile.height()
        );
        assert!(dark > 20, "tile at ({x0},{y0}) is almost empty");

        // Spot-check a few rows against the same region of the full-page render.
        let mut mismatches = 0;
        for row in (0..usize::from(tile.height())).step_by(37) {
            for column in (0..usize::from(tile.width())).step_by(41) {
                let a = (row + y0 as usize) * full_stride + (column + x0 as usize) * 4;
                let b = row * tile_stride + column * 4;
                if a + 3 < full_data.len() && (full_data[a] as i32 - tile_data[b] as i32).abs() > 2
                {
                    mismatches += 1;
                }
            }
        }
        assert_eq!(
            mismatches, 0,
            "tile at ({x0},{y0}) disagrees with the full render"
        );
    }
}
