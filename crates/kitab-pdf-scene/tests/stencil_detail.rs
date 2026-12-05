//! A reduced ImageMask must be upgraded when a deep zoom needs the original samples.
use kitab_pdf_scene::{Item, device::compile_page_at, hayro_syntax::Pdf};

fn mask_pdf() -> Pdf {
    let (width, height) = (4096, 3072);
    let mask = vec![0x55u8; width * height / 8];
    let mut image = format!("<< /Type /XObject /Subtype /Image /ImageMask true /Width {width} /Height {height} /BitsPerComponent 1 /Length {} >>\nstream\n", mask.len()).into_bytes();
    image.extend(mask);
    image.extend_from_slice(b"\nendstream");
    let content = b"q 512 0 0 384 0 0 cm /Im0 Do Q";
    let mut stream = format!("<< /Length {} >>\nstream\n", content.len()).into_bytes();
    stream.extend_from_slice(content);
    stream.extend_from_slice(b"\nendstream");
    let objects = [
        b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
        b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
        b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 512 384] /Resources << /XObject << /Im0 4 0 R >> >> /Contents 5 0 R >>".to_vec(),
        image,
        stream,
    ];
    let mut pdf = b"%PDF-1.7\n".to_vec();
    let mut offsets = vec![0];
    for (index, object) in objects.iter().enumerate() {
        offsets.push(pdf.len());
        pdf.extend_from_slice(format!("{} 0 obj\n", index + 1).as_bytes());
        pdf.extend_from_slice(object);
        pdf.extend_from_slice(b"\nendobj\n");
    }
    let xref = pdf.len();
    pdf.extend_from_slice(format!("xref\n0 {}\n0000000000 65535 f \n", offsets.len()).as_bytes());
    for offset in &offsets[1..] {
        pdf.extend_from_slice(format!("{offset:010} 00000 n \n").as_bytes());
    }
    pdf.extend_from_slice(
        format!(
            "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n",
            offsets.len()
        )
        .as_bytes(),
    );
    Pdf::new(pdf).expect("synthetic PDF")
}

#[test]
fn a_downsampled_stencil_upgrades_to_original_detail_and_keeps_its_page_extent() {
    let pdf = mask_pdf();
    let (preview, skipped, preview_info) = compile_page_at(&pdf, 0, 0.25).unwrap();
    assert_eq!(skipped, 0);
    assert_eq!(
        preview_info.scaled_images, 1,
        "a reduced mask needs future quality upgrades"
    );
    let (sharp, skipped, sharp_info) = compile_page_at(&pdf, 0, 8.0).unwrap();
    assert_eq!(skipped, 0);
    assert_eq!(
        sharp_info.scaled_images, 0,
        "native samples are reusable at every deeper zoom"
    );
    let image = |scene: &kitab_pdf_scene::PageScene| {
        scene
            .items
            .iter()
            .find_map(|item| match item {
                Item::Image {
                    width,
                    height,
                    matrix,
                    ..
                } => Some((*width, *height, *matrix)),
                _ => None,
            })
            .expect("stencil image")
    };
    let (pw, ph, pm) = image(&preview);
    let (sw, sh, sm) = image(&sharp);
    assert!(pw < sw && ph < sh, "deep zoom must preserve more samples");
    assert_eq!((sw, sh), (4096, 3072));
    for (a, b) in [
        (pw as f32 * pm[0], sw as f32 * sm[0]),
        (ph as f32 * pm[3], sh as f32 * sm[3]),
    ] {
        assert!(
            (a - b).abs() < 0.001,
            "quality changes must not move or stretch the scan"
        );
    }
    let alphas = |scene: &kitab_pdf_scene::PageScene| {
        scene
            .items
            .iter()
            .find_map(|item| match item {
                Item::Image { rgba, .. } => Some(
                    rgba.chunks_exact(4)
                        .take(16)
                        .map(|p| p[3])
                        .collect::<Vec<_>>(),
                ),
                _ => None,
            })
            .unwrap()
    };
    assert!(
        alphas(&preview)
            .iter()
            .all(|alpha| (126..=128).contains(alpha))
    );
    let sharp_alphas = alphas(&sharp);
    assert!(sharp_alphas.contains(&0) && sharp_alphas.contains(&255));
}
