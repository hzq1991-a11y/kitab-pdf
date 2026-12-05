//! Self-contained PDF regressions for glyph, image and transparency-group masks.
//! These fixtures exercise hayro callbacks as well as native CPU compositing.

use kitab_pdf_scene::device::compile_page;
use kitab_pdf_scene::hayro_syntax::Pdf;
use kitab_render_cpu::native::{
    SceneOptions, render_into_with_settings, render_scene, render_scene_region,
};
use vello_cpu::{Pixmap, RenderSettings};

fn stream(dictionary: &str, data: &[u8]) -> Vec<u8> {
    let mut object = format!("<< {dictionary} /Length {} >>\nstream\n", data.len()).into_bytes();
    object.extend_from_slice(data);
    object.extend_from_slice(b"\nendstream");
    object
}

fn document(objects: Vec<Vec<u8>>) -> Pdf {
    let mut bytes = b"%PDF-1.7\n".to_vec();
    let mut offsets = vec![0];
    for (index, object) in objects.iter().enumerate() {
        offsets.push(bytes.len());
        bytes.extend_from_slice(format!("{} 0 obj\n", index + 1).as_bytes());
        bytes.extend_from_slice(object);
        bytes.extend_from_slice(b"\nendobj\n");
    }
    let xref = bytes.len();
    bytes.extend_from_slice(format!("xref\n0 {}\n0000000000 65535 f \n", offsets.len()).as_bytes());
    for offset in &offsets[1..] {
        bytes.extend_from_slice(format!("{offset:010} 00000 n \n").as_bytes());
    }
    bytes.extend_from_slice(
        format!(
            "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n",
            offsets.len()
        )
        .as_bytes(),
    );
    Pdf::new(bytes).expect("valid compositing fixture")
}

fn fixture(content: &str, mask: &str, mask_options: &str, group: &str) -> Pdf {
    fixture_with_mask_bbox(content, mask, mask_options, group, [0, 0, 100, 80])
}

fn fixture_with_mask_bbox(
    content: &str,
    mask: &str,
    mask_options: &str,
    group: &str,
    mask_bbox: [i32; 4],
) -> Pdf {
    let resources = format!(
        "<< /Font << /F1 5 0 R /T3 12 0 R >> \
         /ExtGState << \
           /Mask << /SMask << /G 6 0 R {mask_options} >> >> \
           /InnerMask << /SMask << /S /Luminosity /G 9 0 R >> >> \
           /Half << /ca 0.5 /CA 0.5 >> \
           /Multiply << /BM /Multiply >> >> \
         /XObject << /Group 7 0 R /Image 8 0 R /Inner 10 0 R >> \
         /Pattern << /P 11 0 R >> >>"
    );
    let [x0, y0, x1, y1] = mask_bbox;
    let form = format!(
        "/Type /XObject /Subtype /Form /BBox [{x0} {y0} {x1} {y1}] \
         /Group << /S /Transparency /CS /DeviceGray >> /Resources {resources}"
    );
    document(vec![
        b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
        b"<< /Type /Pages /Count 1 /Kids [3 0 R] >>".to_vec(),
        format!(
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 80] \
             /Resources {resources} /Contents 4 0 R >>"
        )
        .into_bytes(),
        stream("", content.as_bytes()),
        b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_vec(),
        stream(&form, mask.as_bytes()),
        stream(&form, group.as_bytes()),
        stream(
            "/Type /XObject /Subtype /Image /Width 1 /Height 1 \
             /ColorSpace /DeviceRGB /BitsPerComponent 8",
            &[0, 0, 0],
        ),
        stream(&form, b"0.5 g 0 0 100 80 re f"),
        stream(&form, b"0 g 20 20 40 40 re f 20 20 40 40 re f"),
        stream(
            "/Type /Pattern /PatternType 1 /PaintType 1 /TilingType 1 \
             /BBox [0 0 4 4] /XStep 4 /YStep 4 /Resources << >>",
            b"0 g 0 0 4 4 re f",
        ),
        b"<< /Type /Font /Subtype /Type3 /FontBBox [0 0 700 700] \
          /FontMatrix [0.001 0 0 0.001 0 0] /CharProcs << /H 13 0 R >> \
          /Encoding << /Type /Encoding /Differences [72 /H] >> \
          /FirstChar 72 /LastChar 72 /Widths [700] /Resources << >> >>"
            .to_vec(),
        stream("", b"700 0 0 0 700 700 d1 0 0 700 700 re f"),
    ])
}

const HALF_MASK: &str = "0.5 g 0 0 100 80 re f";
const LUMINOSITY: &str = "/S /Luminosity";

fn draw(pdf: &Pdf) -> Pixmap {
    let (scene, skipped) = compile_page(pdf, 0).expect("compile fixture");
    assert_eq!(skipped, 0, "supported fixture must not skip any drawing");
    render_scene(&scene, &SceneOptions::default())
}

fn pixel(pixmap: &Pixmap, x: usize, y: usize) -> [u8; 4] {
    let offset = (y * usize::from(pixmap.width()) + x) * 4;
    pixmap.data_as_u8_slice()[offset..offset + 4]
        .try_into()
        .unwrap()
}

fn assert_gray(pixmap: &Pixmap, x: usize, y: usize, expected: u8) {
    let actual = pixel(pixmap, x, y);
    assert_eq!(actual[3], 255);
    for channel in &actual[..3] {
        assert!(
            channel.abs_diff(expected) <= 2,
            "pixel ({x},{y}): {actual:?}, expected gray {expected}"
        );
    }
}

fn assert_half_masked_text(text: &str) {
    let plain = draw(&fixture(text, HALF_MASK, LUMINOSITY, ""));
    let masked = draw(&fixture(
        &format!("/Mask gs {text}"),
        HALF_MASK,
        LUMINOSITY,
        "",
    ));
    let mut solid_ink = 0;
    for (reference, actual) in plain
        .data_as_u8_slice()
        .chunks_exact(4)
        .zip(masked.data_as_u8_slice().chunks_exact(4))
    {
        if reference[..3].iter().all(|value| *value <= 2) {
            solid_ink += 1;
            assert!(
                actual[..3].iter().all(|value| (125..=130).contains(value)),
                "a glyph's opaque interior must receive its mask exactly once: {actual:?}"
            );
        }
    }
    assert!(
        solid_ink > 40,
        "the text fixture must contain solid glyph ink"
    );
}

#[test]
fn directly_masked_filled_and_stroked_outline_glyphs_keep_the_mask() {
    for mode in [0, 1] {
        assert_half_masked_text(&format!(
            "0 g 0 G 2 w BT /F1 40 Tf {mode} Tr 20 20 Td (H) Tj ET"
        ));
    }
}

#[test]
fn filled_and_stroked_text_masks_the_complete_text_operation_once() {
    let text = "0 g 0 G 2 w BT /F1 40 Tf 2 Tr 20 20 Td (H) Tj ET";
    let plain = draw(&fixture(text, HALF_MASK, LUMINOSITY, ""));
    let masked = draw(&fixture(
        &format!("/Mask gs {text}"),
        HALF_MASK,
        LUMINOSITY,
        "",
    ));
    let mut solid_ink = 0;
    for (reference, actual) in plain
        .data_as_u8_slice()
        .chunks_exact(4)
        .zip(masked.data_as_u8_slice().chunks_exact(4))
    {
        let expected = (255.0 - 128.0 * (1.0 - f64::from(reference[0]) / 255.0)).round() as u8;
        assert!(
            actual[0].abs_diff(expected) <= 3,
            "Tr2's fill and stroke share one mask: {actual:?}, expected {expected}"
        );
        solid_ink += usize::from(reference[0] <= 2);
    }
    assert!(solid_ink > 40, "the combined glyph must contain solid ink");
}

#[test]
fn directly_masked_type3_inherits_the_mask_without_applying_it_twice() {
    assert_half_masked_text("0 g BT /T3 40 Tf 20 20 Td (H) Tj ET");
}

#[test]
fn a_glyph_mask_stays_in_page_space_when_rendering_a_tile() {
    let pdf = fixture(
        "/Mask gs 0 g BT /T3 40 Tf 20 20 Td (H) Tj ET",
        "1 g 35 0 65 80 re f",
        LUMINOSITY,
        "",
    );
    let pixels = draw(&pdf);
    assert_gray(&pixels, 25, 40, 255);
    assert_gray(&pixels, 40, 40, 0);
    let (scene, skipped) = compile_page(&pdf, 0).unwrap();
    assert_eq!(skipped, 0);
    let tile = render_scene_region(&scene, &SceneOptions::default(), (20.0, 30.0, 50.0, 60.0));
    for y in 0..30 {
        for x in 0..30 {
            assert_eq!(pixel(&tile, x, y), pixel(&pixels, x + 20, y + 30));
        }
    }
}

#[test]
fn directly_masked_paths_keep_the_mask() {
    let pixels = draw(&fixture(
        "/Mask gs 0 g 20 20 40 40 re f",
        HALF_MASK,
        LUMINOSITY,
        "",
    ));
    assert_gray(&pixels, 40, 40, 128);
    assert_gray(&pixels, 10, 40, 255);
}

#[test]
fn masked_raster_image_keeps_the_mask() {
    let pixels = draw(&fixture(
        "q /Mask gs 40 0 0 40 20 20 cm /Image Do Q",
        HALF_MASK,
        LUMINOSITY,
        "",
    ));
    assert_gray(&pixels, 40, 40, 128);
    assert_gray(&pixels, 10, 40, 255);
}

#[test]
fn a_group_mask_applies_once_to_overlapping_glyphs_and_paths() {
    let group = "0 g 20 20 40 40 re f 20 20 40 40 re f \
                 BT /T3 40 Tf 20 20 Td (H) Tj ET";
    for (opacity, expected) in [("", 128), ("/Half gs", 191)] {
        let pixels = draw(&fixture(
            &format!("{opacity} /Mask gs /Group Do"),
            HALF_MASK,
            LUMINOSITY,
            group,
        ));
        assert_gray(&pixels, 40, 40, expected);
        assert_gray(&pixels, 55, 40, expected);
    }
}

#[test]
fn nested_group_masks_multiply_without_losing_the_outer_mask() {
    let pdf = fixture(
        "/Mask gs /Group Do",
        HALF_MASK,
        LUMINOSITY,
        "q /InnerMask gs /Inner Do Q 0 g 70 20 20 40 re f",
    );
    let pixels = draw(&pdf);
    assert_gray(&pixels, 40, 40, 191);
    assert_gray(&pixels, 80, 40, 128);
    assert_gray(&pixels, 65, 40, 255);

    let (scene, skipped) = compile_page(&pdf, 0).unwrap();
    assert_eq!(skipped, 0);
    let tile = render_scene_region(&scene, &SceneOptions::default(), (10.0, 8.0, 90.0, 72.0));
    for y in 0..64 {
        for x in 0..80 {
            assert_eq!(pixel(&tile, x, y), pixel(&pixels, x + 10, y + 8));
        }
    }
    let mut parallel = vec![0; pixels.data_as_u8_slice().len()];
    render_into_with_settings(
        &scene,
        &SceneOptions::default(),
        &mut parallel,
        RenderSettings {
            num_threads: 4,
            ..RenderSettings::default()
        },
    );
    assert_eq!(parallel, pixels.data_as_u8_slice());
}

#[test]
fn luminosity_mask_retains_its_nonblack_backdrop() {
    let pixels = draw(&fixture(
        "/Mask gs 0 g 10 10 80 60 re f",
        "0 g 0 0 50 80 re f",
        "/S /Luminosity /BC [1]",
        "",
    ));
    assert_gray(&pixels, 20, 40, 255);
    assert_gray(&pixels, 75, 40, 0);
}

#[test]
fn mask_transfer_function_transforms_the_finished_coverage() {
    let pixels = draw(&fixture(
        "/Mask gs 0 g 10 10 80 60 re f",
        "0 g 0 0 50 80 re f 1 g 50 0 50 80 re f",
        "/S /Luminosity /TR << /FunctionType 2 /Domain [0 1] /C0 [1] /C1 [0] /N 1 >>",
        "",
    ));
    assert_gray(&pixels, 20, 40, 0);
    assert_gray(&pixels, 75, 40, 255);
}

#[test]
fn alpha_mask_uses_transparency_and_ignores_luminosity_backdrop() {
    let pixels = draw(&fixture(
        "/Mask gs 0 g 10 10 80 60 re f",
        "/Half gs 0 g 0 0 50 80 re f",
        "/S /Alpha /BC [1]",
        "",
    ));
    assert_gray(&pixels, 20, 40, 128);
    assert_gray(&pixels, 75, 40, 255);
}

#[test]
fn luminosity_backdrop_still_supplies_coverage_outside_the_mask_form_bbox() {
    let pixels = draw(&fixture_with_mask_bbox(
        "/Mask gs 0 g 10 10 80 60 re f",
        "0 g 0 0 100 80 re f",
        "/S /Luminosity /BC [1]",
        "",
        [30, 20, 50, 60],
    ));
    assert_gray(&pixels, 20, 40, 0);
    assert_gray(&pixels, 40, 40, 255);
    assert_gray(&pixels, 75, 40, 0);
}

#[test]
fn luminosity_transfer_also_maps_the_backdrop_outside_the_mask_form_bbox() {
    let pixels = draw(&fixture_with_mask_bbox(
        "/Mask gs 0 g 10 10 80 60 re f",
        "0 g 0 0 100 80 re f",
        "/S /Luminosity /BC [0.25] \
         /TR << /FunctionType 2 /Domain [0 1] /C0 [1] /C1 [0] /N 1 >>",
        "",
        [30, 20, 50, 60],
    ));
    assert_gray(&pixels, 20, 40, 64);
    assert_gray(&pixels, 40, 40, 0);
    assert_gray(&pixels, 75, 40, 64);
}

#[test]
fn alpha_mask_transfer_of_zero_applies_outside_the_mask_form_bbox() {
    let pixels = draw(&fixture_with_mask_bbox(
        "/Mask gs 0 g 10 10 80 60 re f",
        "0 g 0 0 100 80 re f",
        "/S /Alpha /TR << /FunctionType 2 /Domain [0 1] /C0 [1] /C1 [0] /N 1 >>",
        "",
        [30, 20, 50, 60],
    ));
    assert_gray(&pixels, 20, 40, 0);
    assert_gray(&pixels, 40, 40, 255);
    assert_gray(&pixels, 75, 40, 0);
}

#[test]
fn unsupported_paints_inside_a_mask_are_included_in_the_skip_count() {
    let pdf = fixture(
        "/Mask gs 0 g 10 10 80 60 re f",
        "/Pattern cs /P scn 0 0 100 80 re f",
        LUMINOSITY,
        "",
    );
    let (_, skipped) = compile_page(&pdf, 0).unwrap();
    assert!(
        skipped > 0,
        "unsupported mask content must reach page diagnostics"
    );
}

#[test]
fn blending_is_represented_for_glyphs_and_groups() {
    for content in [
        "/Multiply gs BT /F1 40 Tf 20 20 Td (H) Tj ET",
        "/Multiply gs /Group Do",
    ] {
        let pdf = fixture(content, HALF_MASK, LUMINOSITY, "0 g 20 20 40 40 re f");
        let (scene, skipped) = compile_page(&pdf, 0).unwrap();
        assert_eq!(skipped, 0);
        assert!(
            scene.items.iter().any(|item| matches!(
                item,
                kitab_pdf_scene::Item::PushGroup {
                    blend_mode: kitab_pdf_scene::BlendMode::Multiply,
                    ..
                }
            )),
            "the scene must preserve the PDF blend function"
        );
    }
}
