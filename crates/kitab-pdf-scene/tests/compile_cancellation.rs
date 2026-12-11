//! Cooperative scene-compilation cancellation (D68, C1).
//!
//! Every fixture here is generated in-process: the tests must not depend on the
//! optional `dist/fixtures` files, and a cancellation bug must be visible from
//! the sample counts alone rather than from wall-clock timing.
use kitab_pdf_scene::device::{SceneInfo, compile_page_at, compile_page_at_when};
use kitab_pdf_scene::hayro_syntax::Pdf;
use kitab_pdf_scene::{Item, PageScene, SceneError};
use std::cell::Cell;

struct Builder {
    objects: Vec<Vec<u8>>,
}

impl Builder {
    /// Object 1 is the catalog and object 2 the page tree.
    fn new() -> Self {
        Self {
            objects: vec![Vec::new(), Vec::new()],
        }
    }

    fn add(&mut self, body: impl AsRef<[u8]>) -> usize {
        self.objects.push(body.as_ref().to_vec());
        self.objects.len()
    }

    fn stream(&mut self, data: &str) -> usize {
        let body = format!("<< /Length {} >>\nstream\n{data}\nendstream", data.len());
        self.add(body)
    }

    fn page(&mut self, content: usize, resources: &str) -> usize {
        self.add(format!(
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 300 300] \
             /Resources {resources} /Contents {content} 0 R >>"
        ))
    }

    fn finish(mut self, pages: &[usize]) -> Pdf {
        self.objects[0] = b"<< /Type /Catalog /Pages 2 0 R >>".to_vec();
        let kids = pages
            .iter()
            .map(|page| format!("{page} 0 R"))
            .collect::<Vec<_>>()
            .join(" ");
        self.objects[1] =
            format!("<< /Type /Pages /Count {} /Kids [{kids}] >>", pages.len()).into_bytes();
        let mut bytes = b"%PDF-1.7\n".to_vec();
        let mut offsets = vec![0];
        for (index, object) in self.objects.iter().enumerate() {
            offsets.push(bytes.len());
            bytes.extend_from_slice(format!("{} 0 obj\n", index + 1).as_bytes());
            bytes.extend_from_slice(object);
            bytes.extend_from_slice(b"\nendobj\n");
        }
        let xref = bytes.len();
        bytes.extend_from_slice(
            format!("xref\n0 {}\n0000000000 65535 f \n", offsets.len()).as_bytes(),
        );
        for offset in &offsets[1..] {
            bytes.extend_from_slice(format!("{offset:010} 00000 n \n").as_bytes());
        }
        bytes.extend_from_slice(
            format!(
                "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n",
                offsets.len(),
            )
            .as_bytes(),
        );
        Pdf::new(bytes).expect("valid generated fixture")
    }
}

/// A page whose content stream holds `count` independent stroke operations.
fn long_stream_pdf(count: usize) -> Pdf {
    let mut builder = Builder::new();
    let mut content = String::new();
    for index in 0..count {
        let x = (index % 200) as f32;
        let y = (index / 200 % 200) as f32;
        content.push_str(&format!("{x} {y} m {} {} l S\n", x + 1.0, y + 1.0));
    }
    let stream = builder.stream(&content);
    let page = builder.page(stream, "<< >>");
    builder.finish(&[page])
}

/// A page that draws a Form XObject 3000 times; each call replays inner ops.
fn nested_form_pdf(count: usize) -> Pdf {
    let mut builder = Builder::new();
    let mut inner = String::new();
    for index in 0..count {
        let x = (index % 100) as f32;
        inner.push_str(&format!("{x} 0 m {x} 8 l S\n"));
    }
    let form = builder.add(format!(
        "<< /Type /XObject /Subtype /Form /BBox [0 0 300 300] /Length {} >>\
         \nstream\n{inner}\nendstream",
        inner.len(),
    ));
    let outer = "q /X1 Do Q\n".repeat(40);
    let content = builder.stream(&outer);
    let page = builder.page(content, &format!("<< /XObject << /X1 {form} 0 R >> >>"));
    builder.finish(&[page])
}

/// A page painting through a soft mask whose group replays many operations.
fn soft_mask_pdf(count: usize) -> Pdf {
    let mut builder = Builder::new();
    let mut mask = String::new();
    for index in 0..count {
        let x = (index % 100) as f32;
        mask.push_str(&format!("{x} 0 m {x} 20 l S\n"));
    }
    let group = builder.add(format!(
        "<< /Type /XObject /Subtype /Form /BBox [0 0 300 300] \
         /Group << /S /Transparency >> /Length {} >>\nstream\n{mask}\nendstream",
        mask.len(),
    ));
    let smask = builder.add(format!(
        "<< /Type /ExtGState /SMask << /S /Alpha /G {group} 0 R >> >>"
    ));
    let content = builder.stream("q /GS0 gs 0 0 200 200 re f Q");
    let page = builder.page(content, &format!("<< /ExtGState << /GS0 {smask} 0 R >> >>"));
    builder.finish(&[page])
}

/// A Type3 font whose single CharProc replays `count` operations per glyph.
fn type3_pdf(count: usize) -> Pdf {
    let mut builder = Builder::new();
    let mut proc = String::from("1000 0 0 0 1000 1000 d1\n");
    for index in 0..count {
        let x = (index % 500) as f32;
        proc.push_str(&format!("{x} 0 m {x} 500 l S\n"));
    }
    let char_proc = builder.stream(&proc);
    let font = builder.add(format!(
        "<< /Type /Font /Subtype /Type3 /FontMatrix [0.001 0 0 0.001 0 0] \
         /FontBBox [0 0 1000 1000] /CharProcs << /a {char_proc} 0 R >> \
         /Encoding << /Type /Encoding /Differences [97 /a] >> \
         /FirstChar 97 /LastChar 97 /Widths [500] >>"
    ));
    let content = builder.stream("BT /F1 200 Tf 20 40 Td (aaaaaaaa) Tj ET");
    let page = builder.page(content, &format!("<< /Font << /F1 {font} 0 R >> >>"));
    builder.finish(&[page])
}

/// A page painting one 8-bit gray image whose `/Decode` is the inverted default,
/// so the decoder runs its per-sample conversion over the whole image.
fn gray_image_pdf(width: u32, height: u32) -> Pdf {
    let mut builder = Builder::new();
    let pixels: Vec<u8> = (0..width as usize * height as usize)
        .map(|index| (index.wrapping_mul(7) % 251) as u8)
        .collect();
    let mut body = format!(
        "<< /Type /XObject /Subtype /Image /Width {width} /Height {height} \
         /ColorSpace /DeviceGray /BitsPerComponent 8 /Decode [1 0] /Length {} >>\nstream\n",
        pixels.len()
    )
    .into_bytes();
    body.extend_from_slice(&pixels);
    body.extend_from_slice(b"\nendstream");
    let image = builder.add(body);
    let content = builder.stream(&format!("q {width} 0 0 {height} 0 0 cm /Im0 Do Q"));
    let page = builder.page(content, &format!("<< /XObject << /Im0 {image} 0 R >> >>"));
    builder.finish(&[page])
}

/// A page painting one 1-bit stencil image mask, the decoder path scanned book
/// pages use for their whole-page masks.
fn stencil_mask_pdf(width: u32, height: u32) -> Pdf {
    let mut builder = Builder::new();
    let row_bytes = (width as usize).div_ceil(8);
    let mut mask = vec![0_u8; row_bytes * height as usize];
    for (y, row) in mask.chunks_mut(row_bytes).enumerate() {
        for (x, byte) in row.iter_mut().enumerate() {
            *byte = if (x + y) % 2 == 0 { 0xAA } else { 0x55 };
        }
    }
    let mut body = format!(
        "<< /Type /XObject /Subtype /Image /Width {width} /Height {height} \
         /ImageMask true /Decode [1 0] /Length {} >>\nstream\n",
        mask.len()
    )
    .into_bytes();
    body.extend_from_slice(&mask);
    body.extend_from_slice(b"\nendstream");
    let image = builder.add(body);
    let content = builder.stream(&format!("q 1 0 0 rg {width} 0 0 {height} 0 0 cm /Im0 Do Q"));
    let page = builder.page(content, &format!("<< /XObject << /Im0 {image} 0 R >> >>"));
    builder.finish(&[page])
}

/// A page filling a rectangle with a shading pattern, the path whose texture
/// sampling runs one shading evaluation per pixel.
fn shading_fill_pdf() -> Pdf {
    let mut builder = Builder::new();
    let function = builder.add("<< /FunctionType 2 /Domain [0 1] /C0 [1 0 0] /C1 [0 0 1] /N 1 >>");
    let shading = builder.add(format!(
        "<< /ShadingType 2 /ColorSpace /DeviceRGB /Coords [0 0 300 0] \
         /Function {function} 0 R /Extend [true true] >>"
    ));
    let pattern = builder.add(format!("<< /PatternType 2 /Shading {shading} 0 R >>"));
    let content = builder.stream("/Pattern cs /P1 scn 0 0 300 300 re f");
    let page = builder.page(content, &format!("<< /Pattern << /P1 {pattern} 0 R >> >>"));
    builder.finish(&[page])
}

fn cancelled<T>(result: Result<Option<T>, SceneError>, why: &str) -> Option<T> {
    match result {
        Ok(None) => None,
        Ok(Some(_)) => panic!("{why}: a cancelled recording leaked a scene"),
        Err(error) => panic!("{why}: unexpected error {error}"),
    }
}

/// Counts predicate calls; returns `true` until `budget` calls were made.
fn budget(budget: usize) -> (impl Fn() -> bool, std::rc::Rc<Cell<usize>>) {
    let calls = std::rc::Rc::new(Cell::new(0));
    let counter = calls.clone();
    let check = move || {
        let seen = counter.get();
        counter.set(seen + 1);
        seen < budget
    };
    (check, calls)
}

#[test]
fn unconditional_and_checked_compilation_are_identical() {
    let pdf = long_stream_pdf(600);
    for page in 0..1 {
        let reference = compile_page_at(&pdf, page, 2.0).expect("unconditional compile");
        let always = compile_page_at_when(&pdf, page, 2.0, &|| true)
            .expect("checked compile")
            .expect("always-true demand cannot cancel");
        assert_eq!(reference.0, always.0, "scene items must be identical");
        assert_eq!(reference.1, always.1, "skipped count must be identical");
        assert_info_equal(&reference.2, &always.2);
    }
}

fn assert_info_equal(left: &SceneInfo, right: &SceneInfo) {
    assert_eq!(left.detail, right.detail);
    assert_eq!(left.scaled_images, right.scaled_images);
    assert_eq!(left.image_bytes, right.image_bytes);
    assert_eq!(
        format!("{:?}", left.diagnostics),
        format!("{:?}", right.diagnostics)
    );
}

#[test]
fn a_stale_request_is_rejected_before_any_recording() {
    let pdf = long_stream_pdf(4000);
    let (check, calls) = budget(0);
    let result = compile_page_at_when(&pdf, 0, 2.0, &check);
    assert!(cancelled(result, "entry cancel").is_none());
    assert_eq!(calls.get(), 1, "an expired request must be sampled once");
}

#[test]
fn cancellation_stops_a_long_content_stream_early() {
    let pdf = long_stream_pdf(20_000);
    let (check, calls) = budget(30);
    let result = compile_page_at_when(&pdf, 0, 2.0, &check);
    assert!(cancelled(result, "mid-stream cancel").is_none());
    // 20k operations at one sample per 64 boundaries would be ~312 calls; the
    // cancelled recording must stop around the thirtieth sample instead.
    let seen = calls.get();
    assert!(seen >= 30, "cancellation never sampled: {seen}");
    assert!(seen < 60, "cancellation did not stop the stream: {seen}");
}

#[test]
fn cancellation_reaches_inside_a_form_xobject() {
    let pdf = nested_form_pdf(3000);
    let (check, calls) = budget(20);
    let result = compile_page_at_when(&pdf, 0, 2.0, &check);
    assert!(cancelled(result, "form cancel").is_none());
    // The outer stream only has 40 `Do` calls; samples beyond that can only come
    // from replaying the Form's own content stream.
    let seen = calls.get();
    assert!(seen >= 20, "form content was never sampled: {seen}");
    assert!(seen < 50, "form cancellation did not stop replay: {seen}");
}

#[test]
fn cancellation_reaches_inside_a_soft_mask_group() {
    let pdf = soft_mask_pdf(3000);
    let (check, calls) = budget(15);
    let result = compile_page_at_when(&pdf, 0, 2.0, &check);
    assert!(cancelled(result, "soft-mask cancel").is_none());
    let seen = calls.get();
    assert!(seen >= 15, "mask content was never sampled: {seen}");
    assert!(seen < 45, "mask cancellation did not stop replay: {seen}");
}

#[test]
fn cancellation_reaches_inside_a_type3_char_proc() {
    let pdf = type3_pdf(2000);
    let (check, calls) = budget(10);
    let result = compile_page_at_when(&pdf, 0, 2.0, &check);
    assert!(cancelled(result, "type3 cancel").is_none());
    let seen = calls.get();
    assert!(seen >= 10, "Type3 CharProc was never sampled: {seen}");
    assert!(seen < 40, "Type3 cancellation did not stop replay: {seen}");
}

#[test]
fn a_cancelled_latch_cannot_resurrect_later_demand() {
    let pdf = long_stream_pdf(8000);
    let calls = std::rc::Rc::new(Cell::new(0));
    let counter = calls.clone();
    // False at the thirtieth sample, true forever afterwards: the latch must keep
    // the cancellation instead of returning a partially recorded page.
    let check = move || {
        let seen = counter.get();
        counter.set(seen + 1);
        seen != 30
    };
    let result = compile_page_at_when(&pdf, 0, 2.0, &check);
    assert!(cancelled(result, "irreversible latch").is_none());
    assert_eq!(calls.get(), 31, "samples after the cancellation must stop");
}

#[test]
fn a_completed_nested_scene_balances_its_clip_and_group_scopes() {
    let pdf = nested_form_pdf(40);
    let (check, _calls) = budget(usize::MAX);
    let (scene, _skipped, _info) = compile_page_at_when(&pdf, 0, 2.0, &check)
        .expect("compile")
        .expect("unbounded demand");
    assert_balanced(&scene);
}

fn assert_balanced(scene: &PageScene) {
    fn walk(items: &[Item], clips: &mut i32, groups: &mut i32) {
        for item in items {
            match item {
                Item::PushClip { .. } => *clips += 1,
                Item::PopClip => *clips -= 1,
                Item::PushGroup { .. } => *groups += 1,
                Item::PopGroup => *groups -= 1,
                Item::PushMask(mask) => walk(&mask.items, clips, groups),
                _ => {}
            }
            assert!(*clips >= 0, "clip scope underflow");
            assert!(*groups >= 0, "group scope underflow");
        }
    }
    let (mut clips, mut groups) = (0, 0);
    walk(&scene.items, &mut clips, &mut groups);
    assert_eq!(clips, 0, "unbalanced clip scopes");
    assert_eq!(groups, 0, "unbalanced group scopes");
}

#[test]
fn page_range_errors_take_precedence_over_cancellation() {
    let pdf = long_stream_pdf(8);
    let result = compile_page_at_when(&pdf, 7, 2.0, &|| false);
    assert!(matches!(
        result,
        Err(SceneError::PageOutOfRange { page: 7, .. })
    ));
}

#[test]
fn a_long_text_show_is_sampled_per_glyph() {
    let mut builder = Builder::new();
    let font = builder.add("<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>");
    let text = "A".repeat(2000);
    let content = builder.stream(&format!("BT /F1 12 Tf 10 250 Td ({text}) Tj ET"));
    let page = builder.page(content, &format!("<< /Font << /F1 {font} 0 R >> >>"));
    let pdf = builder.finish(&[page]);
    let (check, calls) = budget(20);
    let result = compile_page_at_when(&pdf, 0, 2.0, &check);
    assert!(cancelled(result, "text cancel").is_none());
    let seen = calls.get();
    assert!(seen >= 20, "glyph boundaries were never sampled: {seen}");
    assert!(seen < 50, "text cancellation did not stop the show: {seen}");
}

#[test]
fn an_inverted_gray_image_page_compiles_identically_when_never_cancelled() {
    let pdf = gray_image_pdf(300, 300);
    let reference = compile_page_at(&pdf, 0, 2.0).expect("unconditional compile");
    let (check, _calls) = budget(usize::MAX);
    let (scene, skipped, info) = compile_page_at_when(&pdf, 0, 2.0, &check)
        .expect("checked compile")
        .expect("always-true demand cannot cancel");
    assert_eq!(reference.0, scene, "scene items must be identical");
    assert_eq!(reference.1, skipped, "skipped count must be identical");
    assert_info_equal(&reference.2, &info);
    assert!(
        scene
            .items
            .iter()
            .any(|item| matches!(item, Item::Image { .. })),
        "the fixture must actually record its image"
    );
}

#[test]
fn cancellation_lands_inside_an_image_decode() {
    let pdf = gray_image_pdf(300, 300);
    // Samples before the decode: compile entry, image entry, decoder entry and
    // the post-filter check. The fifth sample is already inside the decoder's
    // own sample-conversion loop.
    let (check, calls) = budget(5);
    let result = compile_page_at_when(&pdf, 0, 2.0, &check);
    assert!(cancelled(result, "image decode cancel").is_none());
    let seen = calls.get();
    assert!(seen >= 5, "the decoder was never sampled: {seen}");
    assert!(seen <= 8, "cancellation did not stop the decode: {seen}");
}

#[test]
fn a_shading_filled_page_compiles_identically_when_never_cancelled() {
    let pdf = shading_fill_pdf();
    let reference = compile_page_at(&pdf, 0, 2.0).expect("unconditional compile");
    let (check, _calls) = budget(usize::MAX);
    let (scene, skipped, info) = compile_page_at_when(&pdf, 0, 2.0, &check)
        .expect("checked compile")
        .expect("always-true demand cannot cancel");
    assert_eq!(reference.0, scene, "scene items must be identical");
    assert_eq!(reference.1, skipped, "skipped count must be identical");
    assert_info_equal(&reference.2, &info);
}

#[test]
fn cancellation_lands_inside_shading_texture_sampling() {
    let pdf = shading_fill_pdf();
    // Samples before the sampling rows: compile entry, encode entry and the
    // sample-loop entry. The fourth and fifth samples are sample rows 0 and 32.
    let (check, calls) = budget(5);
    let result = compile_page_at_when(&pdf, 0, 2.0, &check);
    assert!(cancelled(result, "shading cancel").is_none());
    let seen = calls.get();
    assert!(seen >= 5, "shading sampling was never sampled: {seen}");
    assert!(
        seen <= 8,
        "cancellation did not stop shading sampling: {seen}"
    );
}

#[test]
fn cancellation_lands_inside_an_stencil_mask_decode() {
    let pdf = stencil_mask_pdf(512, 256);
    let (check, calls) = budget(5);
    let result = compile_page_at_when(&pdf, 0, 2.0, &check);
    assert!(cancelled(result, "stencil decode cancel").is_none());
    let seen = calls.get();
    assert!(seen >= 5, "the stencil decoder was never sampled: {seen}");
    assert!(
        seen <= 8,
        "cancellation did not stop the stencil decode: {seen}"
    );
}
