//! Raster pixel decoding against the scanned sample.

use kitab_hep::container::HepFile;
use kitab_hep::scene::DecodedScene;
use std::path::Path;

fn sample(name: &str) -> Option<Vec<u8>> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../../spike/hep")
        .join(name);
    if !path.is_file() {
        eprintln!("skipping: {} missing", path.display());
        return None;
    }
    Some(std::fs::read(&path).unwrap())
}

#[test]
fn scanned_page_layers_decode() {
    let Some(archive) = sample("10-scanned-and-images-parsed-data.hep") else {
        return;
    };
    let file = HepFile::parse(&archive).unwrap();
    let scene = DecodedScene::load(&file).unwrap();
    let layers = scene.raster_layers.as_ref().expect("raster layers");
    assert_eq!(layers.layers.len(), 4);

    let images = layers.load_pixels(&file).unwrap();
    assert_eq!(images.len(), 4);
    let first = images[0].as_ref().expect("first layer decodes");
    assert_eq!((first.width, first.height), (1240, 1754));
    assert_eq!(first.rgba.len(), 1240 * 1754 * 4);
    // A scan is not a single flat colour: sample a few pixels and require variation.
    let first_pixel = &first.rgba[0..4];
    let varied = first
        .rgba
        .chunks_exact(4)
        .step_by(997)
        .any(|pixel| pixel != first_pixel);
    assert!(varied, "decoded scan looks uniform");

    // Layer 1 is a 1-bit mask on page 2.
    let second = images[1].as_ref().expect("second layer decodes");
    assert_eq!((second.width, second.height), (300, 200));
    let dark = second
        .rgba
        .chunks_exact(4)
        .filter(|pixel| pixel[0] == 0)
        .count();
    assert!(dark > 0, "1-bit layer has no set pixels");
}
