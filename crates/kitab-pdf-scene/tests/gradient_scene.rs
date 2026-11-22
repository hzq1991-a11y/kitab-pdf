//! Compiling shadings into sampled textures.

use kitab_pdf_scene::{Item, Paint, device::compile_page, hayro_syntax::Pdf};
use std::path::Path;

#[test]
fn axial_and_radial_shadings_become_textures() {
    let path =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../spike/fixtures/gradient-test.pdf");
    if !path.is_file() {
        return;
    }
    let bytes = std::fs::read(&path).unwrap();
    let pdf = Pdf::new(bytes).unwrap();
    let (scene, skipped) = compile_page(&pdf, 0).unwrap();
    eprintln!("items={} skipped={skipped}", scene.items.len());
    for (index, item) in scene.items.iter().enumerate() {
        match item {
            Item::Fill { paint, .. } => match paint {
                Paint::Image { width, height, .. } => {
                    eprintln!("  [{index}] shading texture {width}x{height}")
                }
                other => eprintln!("  [{index}] fill {other:?}"),
            },
            other => eprintln!("  [{index}] {other:?}"),
        }
    }
    let textures = scene
        .items
        .iter()
        .filter(|item| {
            matches!(
                item,
                Item::Fill {
                    paint: Paint::Image { .. },
                    ..
                }
            )
        })
        .count();
    assert_eq!(
        textures, 2,
        "both shadings should compile into sampled textures"
    );
}

#[test]
fn debug_smask_items() {
    let path =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../spike/fixtures/smask-luminosity.pdf");
    if !path.is_file() {
        return;
    }
    let bytes = std::fs::read(&path).unwrap();
    let pdf = Pdf::new(bytes).unwrap();
    let (scene, skipped) = compile_page(&pdf, 0).unwrap();
    eprintln!("items={} skipped={skipped}", scene.items.len());
    for (index, item) in scene.items.iter().enumerate() {
        match item {
            Item::PushMask(mask) => eprintln!(
                "  [{index}] PushMask kind={:?} items={}",
                mask.kind,
                mask.items.len()
            ),
            other => eprintln!("  [{index}] {other:?}"),
        }
    }
}
