//! Independent MuPDF oracle for identity non-isolated group passthrough.
//! The native side bypasses routing and display contrast, so fallback cannot
//! turn an incorrectly isolated PageScene into an apparent pixel match.

use kitab_core::RenderRequest;
use kitab_engine_mupdf::MupdfEngine;
use kitab_pdf_scene::{
    BlendMode, FillRule, Item, PageScene, device::compile_page_at, hayro_syntax::Pdf,
};
use kitab_render_cpu::native::{SceneOptions, render_scene, render_scene_region};
use kitab_ui::engine::DocEngine;
use std::sync::atomic::{AtomicU64, Ordering};
use vello_cpu::kurbo::{Affine, Rect, Shape};

const MODES: [&str; 16] = [
    "Normal",
    "Multiply",
    "Screen",
    "Overlay",
    "Darken",
    "Lighten",
    "ColorDodge",
    "ColorBurn",
    "HardLight",
    "SoftLight",
    "Difference",
    "Exclusion",
    "Hue",
    "Saturation",
    "Color",
    "Luminosity",
];
const RGB: &str = "/I false /CS /DeviceRGB";
const ISOLATED_RGB: &str = "/I true /CS /DeviceRGB";
const RECTANGLE: &str = "/B gs 0.2 0.7 0.4 rg 20 20 56 40 re f";
const OVERLAP: &str = "/Half gs /B gs 0.2 0.7 0.4 rg 20 20 40 40 re f \
    0.8 0.25 0.5 rg 40 20 36 40 re f";

fn fixture_tolerance(mode: &str, case: &str, content: &str) -> u8 {
    // This exact two-source ColorDodge fixture measures a maximum delta of 9
    // both directly on the page and through passthrough. Its Scene and native
    // pixels match the direct control exactly. Retain the original bound of 8
    // for every single-source fixture and every other mode/content combination.
    if mode == "ColorDodge" && case == "overlap" && content == OVERLAP {
        9
    } else {
        8
    }
}

fn stream(dictionary: &str, data: &[u8]) -> Vec<u8> {
    let mut bytes = format!("<< {dictionary} /Length {} >>\nstream\n", data.len()).into_bytes();
    bytes.extend_from_slice(data);
    bytes.extend_from_slice(b"\nendstream");
    bytes
}

fn fixture(
    mode: &str,
    page: &str,
    group: &str,
    group_options: &str,
    inner: &str,
    inner_options: &str,
) -> Vec<u8> {
    fixture_with_bbox(
        mode,
        page,
        group,
        group_options,
        inner,
        inner_options,
        "0 0 96 80",
    )
}

fn fixture_with_bbox(
    mode: &str,
    page: &str,
    group: &str,
    group_options: &str,
    inner: &str,
    inner_options: &str,
    group_bbox: &str,
) -> Vec<u8> {
    let resources = format!(
        "<< /ExtGState << /B << /BM /{mode} >> \
         /Half << /ca 0.5 /CA 0.5 >> \
         /Mask << /SMask << /S /Luminosity /G 6 0 R >> >> >> \
         /XObject << /Group 5 0 R /Image 7 0 R /Inner 8 0 R >> >>"
    );
    let form = |options: &str, content: &str, bbox: &str| {
        stream(
            &format!(
                "/Type /XObject /Subtype /Form /BBox [{bbox}] \
                 /Group << /S /Transparency {options} >> /Resources {resources}"
            ),
            content.as_bytes(),
        )
    };
    let objects = vec![
        b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
        b"<< /Type /Pages /Count 1 /Kids [3 0 R] >>".to_vec(),
        format!(
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 96 80] \
             /Resources {resources} /Contents 4 0 R >>"
        )
        .into_bytes(),
        stream(
            "",
            format!("0.65 0.3 0.8 rg 0 0 96 80 re f {page}").as_bytes(),
        ),
        form(group_options, group, group_bbox),
        stream(
            "/Type /XObject /Subtype /Form /BBox [0 0 96 80] \
             /Group << /S /Transparency /CS /DeviceGray >> /Resources << >>",
            b"0.5 g 0 0 96 80 re f",
        ),
        stream(
            "/Type /XObject /Subtype /Image /Width 1 /Height 1 \
             /ColorSpace /DeviceRGB /BitsPerComponent 8",
            &[51, 179, 102],
        ),
        form(inner_options, inner, "0 0 96 80"),
    ];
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
    bytes
}

fn mupdf(bytes: &[u8]) -> Vec<u8> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let path = std::env::temp_dir().join(format!(
        "kitab-nonisolated-oracle-{}-{}.pdf",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::write(&path, bytes).unwrap();
    let engine = MupdfEngine::new(1);
    let (document, _) = engine.open(&path, None).unwrap();
    let result = engine
        .render(
            document,
            RenderRequest {
                page: 0,
                scale: 1.0,
                rotation: 0,
                tile: None,
                generation: 0,
            },
        )
        .unwrap()
        .unwrap();
    engine.close(document);
    remove_when_released(&path);
    assert_eq!((result.width, result.height), (96, 80));
    let mut rgba = result.bgra;
    for pixel in rgba.chunks_exact_mut(4) {
        pixel.swap(0, 2);
    }
    rgba
}

fn remove_when_released(path: &std::path::Path) {
    for _ in 0..200 {
        match std::fs::remove_file(path) {
            Ok(()) => return,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return,
            Err(_) => std::thread::sleep(std::time::Duration::from_millis(10)),
        }
    }
    std::fs::remove_file(path).unwrap();
}

#[derive(Default)]
struct Difference {
    max: u8,
    x: usize,
    y: usize,
    native: [u8; 4],
    oracle: [u8; 4],
}

impl std::fmt::Display for Difference {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "max {} at ({},{}): native {:?}, MuPDF {:?}",
            self.max, self.x, self.y, self.native, self.oracle
        )
    }
}

struct Comparison {
    scene: PageScene,
    native: Vec<u8>,
    oracle: Vec<u8>,
    difference: Difference,
    tile_max: u8,
}

fn maximum_delta(a: &[u8], b: &[u8]) -> u8 {
    assert_eq!(a.len(), b.len());
    a.iter()
        .zip(b)
        .map(|(a, b)| a.abs_diff(*b))
        .max()
        .unwrap_or(0)
}

fn measure(bytes: &[u8], case: &str) -> Comparison {
    let pdf = Pdf::new(bytes.to_vec()).unwrap();
    let (scene, skipped, info) = compile_page_at(&pdf, 0, 2.0).unwrap();
    assert_eq!(skipped, 0, "{case}");
    assert_eq!(info.diagnostics.fallback_reason(), None, "{case}");
    let pixmap = render_scene(&scene, &SceneOptions::default());
    let native = pixmap.data_as_u8_slice().to_vec();
    let oracle = mupdf(bytes);
    let mut difference = Difference::default();
    // Sample background, single-source and overlapping interiors, avoiding
    // integer rectangle edges. Keep measuring after a failure to report maxima.
    for y in [4usize, 12, 25, 40, 55, 68, 76] {
        for x in [4usize, 14, 25, 35, 45, 55, 65, 75, 90] {
            let at = (y * 96 + x) * 4;
            let delta = maximum_delta(&native[at..at + 4], &oracle[at..at + 4]);
            if delta > difference.max {
                difference = Difference {
                    max: delta,
                    x,
                    y,
                    native: native[at..at + 4].try_into().unwrap(),
                    oracle: oracle[at..at + 4].try_into().unwrap(),
                };
            }
        }
    }
    let tile = render_scene_region(&scene, &SceneOptions::default(), (12.0, 12.0, 84.0, 68.0));
    let mut tile_max = 0;
    for y in 0..56 {
        for x in 0..72 {
            let at = (y * 72 + x) * 4;
            let full = ((y + 12) * 96 + x + 12) * 4;
            tile_max = tile_max.max(maximum_delta(
                &tile.data_as_u8_slice()[at..at + 4],
                &native[full..full + 4],
            ));
        }
    }
    Comparison {
        scene,
        native,
        oracle,
        difference,
        tile_max,
    }
}

fn compare(bytes: &[u8], case: &str) {
    let result = measure(bytes, case);
    // The established D46 bound remains unchanged for these fixtures.
    assert!(result.difference.max <= 8, "{case}: {}", result.difference);
    assert!(
        result.tile_max <= 2,
        "{case}: tile maximum {}",
        result.tile_max
    );
}

fn without_full_page_form_clip(scene: &PageScene) -> Option<PageScene> {
    // A Form bypasses the interpreter's redundant-clip elimination, so its
    // whole-page BBox contributes exactly one extra push/pop. Remove only that
    // exact rectangle for the Scene comparison; bounded clips have separate tests.
    let expected = Affine::new([1.0, 0.0, 0.0, -1.0, 0.0, 80.0])
        * Rect::new(0.0, 0.0, 96.0, 80.0).to_path(0.1);
    if !matches!(scene.items.get(1), Some(Item::PushClip { path, rule })
        if *rule == FillRule::NonZero && *path == expected)
        || !matches!(scene.items.last(), Some(Item::PopClip))
    {
        return None;
    }
    let mut normalized = scene.clone();
    normalized.items.remove(1);
    normalized.items.pop();
    Some(normalized)
}

fn assert_fallback(bytes: &[u8], case: &str) {
    let pdf = Pdf::new(bytes.to_vec()).unwrap();
    let (_, _, info) = compile_page_at(&pdf, 0, 2.0).unwrap();
    assert_eq!(
        info.diagnostics.fallback_reason(),
        Some("unsupported PDF compositing"),
        "{case}"
    );
}

#[test]
fn identity_nonisolated_groups_preserve_all_sixteen_child_blends() {
    let mut failures = Vec::new();
    let mut grouped_cases = 0;
    let mut direct_cases = 0;
    for mode in MODES {
        let mut single_max = 0;
        let mut overlap_max = 0;
        let mut flat_single_max = 0;
        let mut flat_overlap_max = 0;
        let mut native_control_max = 0;
        let mut oracle_control_max = 0;
        let mut tile_max = 0;
        for (case, group) in [
            ("path", RECTANGLE),
            ("alpha", "/Half gs /B gs 0.2 0.7 0.4 rg 20 20 56 40 re f"),
            ("image", "q /Half gs /B gs 56 0 0 40 20 20 cm /Image Do Q"),
            (
                "masked-path",
                "/B gs /Mask gs 0.2 0.7 0.4 rg 20 20 56 40 re f",
            ),
            ("overlap", OVERLAP),
        ] {
            let tolerance = fixture_tolerance(mode, case, group);
            // This PDF paints the same operations directly on its page. It does
            // not invoke either transparency Form, so it independently measures
            // any backend error that already occurs without group passthrough.
            let direct = measure(
                &fixture(mode, &format!("q {group} Q"), "", RGB, "", RGB),
                &format!("{mode}/{case}/direct"),
            );
            direct_cases += 1;
            tile_max = tile_max.max(direct.tile_max);
            if case == "overlap" {
                flat_overlap_max = flat_overlap_max.max(direct.difference.max);
            } else {
                flat_single_max = flat_single_max.max(direct.difference.max);
            }
            if direct.difference.max > tolerance {
                failures.push(format!(
                    "{mode}/{case}/direct (bound {tolerance}): {}",
                    direct.difference
                ));
            }
            if direct.tile_max > 2 {
                failures.push(format!("{mode}/{case}/direct: tile {}", direct.tile_max));
            }
            for options in [RGB, "/CS /DeviceRGB", "/I false"] {
                let label = format!("{mode}/{case}/{options}");
                let grouped = measure(&fixture(mode, "/Group Do", group, options, "", RGB), &label);
                grouped_cases += 1;
                tile_max = tile_max.max(grouped.tile_max);
                if case == "overlap" {
                    overlap_max = overlap_max.max(grouped.difference.max);
                } else {
                    single_max = single_max.max(grouped.difference.max);
                }
                if grouped.difference.max > tolerance {
                    failures.push(format!(
                        "{label} (bound {tolerance}): {}",
                        grouped.difference
                    ));
                }
                if tolerance > 8 && grouped.difference.max > direct.difference.max {
                    failures.push(format!(
                        "{label}: exceptional fixture exceeds its direct-page error"
                    ));
                }
                if grouped.tile_max > 2 {
                    failures.push(format!("{label}: tile {}", grouped.tile_max));
                }
                if without_full_page_form_clip(&grouped.scene).as_ref() != Some(&direct.scene) {
                    failures.push(format!("{label}: Scene differs from direct page"));
                }
                let native_delta = maximum_delta(&grouped.native, &direct.native);
                let oracle_delta = maximum_delta(&grouped.oracle, &direct.oracle);
                native_control_max = native_control_max.max(native_delta);
                oracle_control_max = oracle_control_max.max(oracle_delta);
                // MuPDF's identity group round-trip can change its own direct
                // rendering by one level. Native flattening must remain exact.
                if native_delta != 0 || oracle_delta > 1 {
                    failures.push(format!(
                        "{label}: direct control differs, native {native_delta}, MuPDF {oracle_delta}"
                    ));
                }
            }
        }
        println!(
            "{mode}: single_max={single_max}, overlap_max={overlap_max}, \
             direct_single_max={flat_single_max}, direct_overlap_max={flat_overlap_max}, \
             native_control_max={native_control_max}, oracle_control_max={oracle_control_max}, \
             tile_max={tile_max}"
        );
    }
    println!("measured {grouped_cases} grouped cases and {direct_cases} direct-page controls");
    assert!(
        failures.is_empty(),
        "{} failures after measuring every mode; first failures: {:?}",
        failures.len(),
        &failures[..failures.len().min(12)]
    );
}

#[test]
fn passthrough_is_distinct_from_alpha_one_isolation_in_the_oracle() {
    let bytes = fixture("Multiply", "/Group Do", RECTANGLE, RGB, "", RGB);
    let reference = mupdf(&bytes);
    let at = (40 * 96 + 30) * 4;
    for (actual, expected) in reference[at..at + 4].iter().zip([33u8, 54, 82, 255]) {
        assert!(
            actual.abs_diff(expected) <= 3,
            "MuPDF must establish a backdrop-dependent Multiply result: {:?}",
            &reference[at..at + 4]
        );
    }
    let pdf = Pdf::new(bytes).unwrap();
    let (scene, skipped, info) = compile_page_at(&pdf, 0, 2.0).unwrap();
    assert_eq!(skipped, 0);
    assert_eq!(info.diagnostics.fallback_reason(), None);
    assert!(scene.items.iter().any(|item| matches!(
        item,
        Item::PushGroup {
            blend_mode: BlendMode::Multiply,
            ..
        }
    )));
    assert!(
        !scene.items.iter().any(|item| matches!(
            item,
            Item::PushGroup {
                blend_mode: BlendMode::Normal,
                ..
            }
        )),
        "the identity non-isolated form must not create an isolated source"
    );
    compare(
        &fixture("Multiply", "/Group Do", RECTANGLE, RGB, "", RGB),
        "passthrough-backdrop",
    );
    compare(
        &fixture("Multiply", "/Group Do", RECTANGLE, ISOLATED_RGB, "", RGB),
        "isolated-control",
    );
}

#[test]
fn nested_groups_keep_the_nearest_actual_backdrop_and_isolation() {
    for mode in MODES {
        for options in [RGB, ISOLATED_RGB] {
            compare(
                &fixture(
                    mode,
                    "/Group Do",
                    "0.8 0.6 0.3 rg 10 10 48 60 re f /Inner Do",
                    options,
                    RECTANGLE,
                    RGB,
                ),
                &format!("{mode}/nested-passthrough/{options}"),
            );
        }
        // An isolated child remains a real boundary inside a passthrough group.
        compare(
            &fixture(mode, "/Group Do", "/Inner Do", RGB, RECTANGLE, ISOLATED_RGB),
            &format!("{mode}/isolated-child"),
        );
        // A non-isolated retained parent is harmless to blends that are wholly
        // inside an isolated child; the nearest actual layer must stop the scan.
        compare(
            &fixture(
                mode,
                "/Half gs /Group Do",
                "/Inner Do",
                RGB,
                RECTANGLE,
                ISOLATED_RGB,
            ),
            &format!("{mode}/retained-parent-isolated-child"),
        );
    }
}

#[test]
fn passthrough_keeps_parent_and_form_clips_and_restores_them_afterwards() {
    for mode in ["Multiply", "Screen", "ColorDodge", "Hue"] {
        compare(
            &fixture_with_bbox(
                mode,
                "/Group Do 0.1 0.2 0.9 rg 70 64 18 12 re f",
                "/B gs /Half gs 0.2 0.7 0.4 rg -20 -20 136 120 re f",
                RGB,
                "",
                RGB,
                "18 16 64 64",
            ),
            &format!("{mode}/form-bbox-and-restore"),
        );
        compare(
            &fixture(
                mode,
                "q 18 16 46 48 re W n /Group Do Q \
                 0.1 0.2 0.9 rg 70 64 18 12 re f",
                "q 8 8 72 64 re W n /B gs /Half gs \
                 0.2 0.7 0.4 rg -20 -20 136 120 re f Q",
                RGB,
                "",
                RGB,
            ),
            &format!("{mode}/clip-and-restore"),
        );
    }
}

#[test]
fn nonidentity_groups_and_incompatible_spaces_keep_the_compositing_refusal() {
    for (case, page, group, options, inner_options) in [
        ("group-alpha", "/Half gs /Group Do", RECTANGLE, RGB, RGB),
        ("group-blend", "/B gs /Group Do", RECTANGLE, RGB, RGB),
        ("group-mask", "/Mask gs /Group Do", RECTANGLE, RGB, RGB),
        (
            "nested-under-group-alpha",
            "/Half gs /Group Do",
            "/Inner Do",
            RGB,
            RGB,
        ),
        (
            "nested-under-group-mask",
            "/Mask gs /Group Do",
            "/Inner Do",
            RGB,
            RGB,
        ),
        (
            "gray-passthrough",
            "/Group Do",
            RECTANGLE,
            "/I false /CS /DeviceGray",
            RGB,
        ),
        (
            "gray-parent-rgb-child",
            "/Group Do",
            "/Inner Do",
            "/I true /CS /DeviceGray",
            RGB,
        ),
        (
            "gray-parent-inherited-child",
            "/Group Do",
            "/Inner Do",
            "/I true /CS /DeviceGray",
            "/I false",
        ),
        (
            "knockout",
            "/Group Do",
            RECTANGLE,
            "/I false /K true /CS /DeviceRGB",
            RGB,
        ),
        (
            "cmyk",
            "/Group Do",
            RECTANGLE,
            "/I false /CS /DeviceCMYK",
            RGB,
        ),
    ] {
        assert_fallback(
            &fixture("Multiply", page, group, options, RECTANGLE, inner_options),
            case,
        );
    }
}
