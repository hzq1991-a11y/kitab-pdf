//! Link regressions use complete in-memory PDFs, including named destinations.
use kitab_pdf_scene::hayro_syntax::Pdf;
use kitab_pdf_scene::text::{LinkRef, page_links};

fn document(catalog: &str, source: &str, target: &str, annots: &str, extra: &[&str]) -> Pdf {
    let mut objects = vec![
        format!("<< /Type /Catalog /Pages 2 0 R {catalog} >>"),
        "<< /Type /Pages /Kids [3 0 R 4 0 R] /Count 2 >>".into(),
        format!(
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 400 600] {source} /Annots [{annots}] >>"
        ),
        format!("<< /Type /Page /Parent 2 0 R /MediaBox [0 0 400 600] {target} >>"),
    ];
    objects.extend(extra.iter().map(|value| (*value).to_string()));
    let mut bytes = b"%PDF-1.7\n".to_vec();
    let mut offsets = vec![0];
    for (index, object) in objects.iter().enumerate() {
        offsets.push(bytes.len());
        bytes.extend_from_slice(format!("{} 0 obj\n{object}\nendobj\n", index + 1).as_bytes());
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
    Pdf::new(bytes).expect("valid link fixture")
}

fn annot(destination: &str) -> String {
    format!("<< /Subtype /Link /Rect [30 450 100 470] {destination} >>")
}

#[test]
fn direct_destinations_and_goto_actions_use_target_page_coordinates() {
    let annotations = [
        annot("/Dest [4 0 R /XYZ 0 500 null]"),
        annot("/A << /S /GoTo /D [4 0 R /XYZ 0 120 0] >>"),
    ]
    .join(" ");
    let pdf = document("", "", "", &annotations, &[]);
    let links = page_links(&pdf, 0).unwrap();
    assert_eq!(links.len(), 2);
    assert_eq!(links[0].target, LinkRef::Page(1, Some(100.0)));
    assert_eq!(links[1].target, LinkRef::Page(1, Some(480.0)));
    assert!(links.iter().all(|link| link.note_candidate));
    assert_eq!(
        (links[0].x, links[0].y, links[0].w, links[0].h),
        (30.0, 130.0, 70.0, 20.0)
    );
}

#[test]
fn hyperref_structure_names_skip_notes_but_citations_and_unknown_names_remain_candidates() {
    let cases = [
        ("equation.12", false),
        ("equation*.12", false),
        ("AMS.12", false),
        ("section.1", false),
        ("section*.1", false),
        ("subsection.1.2", false),
        ("subsubsection.1.2.3", false),
        ("paragraph.1", false),
        ("subparagraph.1", false),
        ("chapter.1", false),
        ("part.1", false),
        ("appendix.A", false),
        ("figure.1", false),
        ("figure*.1", false),
        ("subfigure.1", false),
        ("table.1", false),
        ("subtable.1", false),
        ("page.1", false),
        ("cite.12", true),
        ("cite.equation.12", true),
        ("Hfootnote.1", true),
        ("footnote.1", true),
        ("custom.1", true),
        ("sectionlike.1", true),
    ];
    let destinations = cases
        .iter()
        .map(|(name, _)| format!("/{name} [4 0 R /XYZ 0 500 null]"))
        .collect::<Vec<_>>()
        .join(" ");
    let annotations = cases
        .iter()
        .enumerate()
        .map(|(index, (name, _))| {
            if index % 2 == 0 {
                annot(&format!("/Dest /{name}"))
            } else {
                annot(&format!("/A << /S /GoTo /D ({name}) >>"))
            }
        })
        .collect::<Vec<_>>()
        .join(" ");
    let pdf = document(
        &format!("/Dests << {destinations} >>"),
        "",
        "",
        &annotations,
        &[],
    );
    let links = page_links(&pdf, 0).unwrap();
    assert_eq!(links.len(), cases.len());
    for (link, (name, expected)) in links.iter().zip(cases) {
        assert_eq!(link.target, LinkRef::Page(1, Some(100.0)), "{name}");
        assert_eq!(link.note_candidate, expected, "{name}");
    }
}

#[test]
fn named_note_hints_survive_aliases_and_follow_the_resolved_action() {
    let annotations = [
        annot("/Dest (custom.alias)"),
        annot("/Dest << /D /equation#2E12 >>"),
        annot("/A << /S /GoTo /D (cite.1) >> /Dest /section.1"),
        annot("/A << /S /GoTo /D (missing) >> /Dest [4 0 R /Fit]"),
    ]
    .join(" ");
    let pdf = document(
        "/Names << /Dests 5 0 R >>",
        "",
        "",
        &annotations,
        &[
            "<< /Names [(custom.alias) (equation.12) (equation.12) [4 0 R /XYZ 0 500 null] (cite.1) [4 0 R /XYZ 0 500 null] (section.1) [4 0 R /Fit]] >>",
        ],
    );
    let links = page_links(&pdf, 0).unwrap();
    assert_eq!(links.len(), 4);
    assert_eq!(
        links
            .iter()
            .map(|link| link.note_candidate)
            .collect::<Vec<_>>(),
        vec![false, false, true, true]
    );
    assert_eq!(links[0].target, LinkRef::Page(1, Some(100.0)));
    assert_eq!(links[1].target, links[0].target);
    assert_eq!(links[2].target, links[0].target);
    assert_eq!(links[3].target, LinkRef::Page(1, None));
}

#[test]
fn legacy_named_destinations_accept_names_strings_and_escaped_bytes() {
    let annotations = [
        annot("/Dest /cite.1"),
        annot("/A << /S /GoTo /D (chapter 1) >>"),
        annot("/Dest <FF80>"),
    ]
    .join(" ");
    let pdf = document(
        "/Dests << /cite.1 [4 0 R /XYZ 0 500 null] /chapter#201 << /D [4 0 R /FitH 400] >> /#FF#80 [4 0 R /Fit] >>",
        "",
        "",
        &annotations,
        &[],
    );
    let links = page_links(&pdf, 0).unwrap();
    assert_eq!(
        links
            .iter()
            .map(|link| link.target.clone())
            .collect::<Vec<_>>(),
        vec![
            LinkRef::Page(1, Some(100.0)),
            LinkRef::Page(1, Some(200.0)),
            LinkRef::Page(1, None)
        ]
    );
    assert_eq!(
        links
            .iter()
            .map(|link| link.note_candidate)
            .collect::<Vec<_>>(),
        vec![true, false, true]
    );
}

#[test]
fn nested_name_tree_resolves_indirect_arrays_and_destination_dictionaries() {
    let annotations = [
        annot("/A << /S /GoTo /D (cite.alpha) >>"),
        annot("/Dest (cite.beta)"),
        annot("/Dest (missing)"),
    ]
    .join(" ");
    let pdf = document(
        "/Names << /Dests 5 0 R >>",
        "",
        "",
        &annotations,
        &[
            "<< /Kids [6 0 R 7 0 R] >>",
            "<< /Limits [(cite.alpha) (cite.alpha)] /Names [(cite.alpha) 8 0 R] >>",
            "<< /Limits [(cite.beta) (cite.beta)] /Names [(cite.beta) 9 0 R] >>",
            "[4 0 R /XYZ 0 540 null]",
            "<< /D [4 0 R /FitBH 320] >>",
        ],
    );
    let links = page_links(&pdf, 0).unwrap();
    assert_eq!(
        links
            .iter()
            .map(|link| link.target.clone())
            .collect::<Vec<_>>(),
        vec![LinkRef::Page(1, Some(60.0)), LinkRef::Page(1, Some(280.0))]
    );
}

#[test]
fn fit_destinations_null_coordinates_and_reversed_rectangles_are_preserved() {
    let annotations = [
        annot("/Dest [4 0 R /XYZ null null null]"),
        annot("/Dest [4 0 R /Fit]"),
        annot("/Dest [4 0 R /FitB]"),
        annot("/Dest [4 0 R /FitH null]"),
        annot("/Dest [4 0 R /FitR 300 100 50 450]"),
    ]
    .join(" ");
    let pdf = document("", "", "", &annotations, &[]);
    let links = page_links(&pdf, 0).unwrap();
    assert_eq!(links.len(), 5);
    for link in &links[..4] {
        assert_eq!(link.target, LinkRef::Page(1, None));
    }
    assert_eq!(links[4].target, LinkRef::Page(1, Some(150.0)));
}

#[test]
fn link_hotspots_follow_the_same_crop_and_intrinsic_rotation_as_rendering() {
    for (rotation, expected) in [
        (0, (10.0, 50.0, 70.0, 20.0)),
        (90, (410.0, 10.0, 20.0, 70.0)),
        (180, (270.0, 410.0, 70.0, 20.0)),
        (270, (50.0, 270.0, 20.0, 70.0)),
    ] {
        let source = format!("/CropBox [20 40 370 520] /Rotate {rotation}");
        let pdf = document("", &source, "", &annot("/Dest [4 0 R /Fit]"), &[]);
        let links = page_links(&pdf, 0).unwrap();
        let link = &links[0];
        assert_eq!(
            (link.x, link.y, link.w, link.h),
            expected,
            "rotation {rotation}"
        );
    }
}

#[test]
fn destinations_follow_target_crop_and_intrinsic_rotation() {
    for (rotation, expected) in [(0, 70.0), (90, 60.0), (180, 410.0), (270, 290.0)] {
        let target = format!("/CropBox [20 40 370 520] /Rotate {rotation}");
        let pdf = document(
            "",
            "",
            &target,
            &annot("/Dest [4 0 R /XYZ 80 450 null]"),
            &[],
        );
        assert_eq!(
            page_links(&pdf, 0).unwrap()[0].target,
            LinkRef::Page(1, Some(expected)),
            "rotation {rotation}"
        );
    }
}

#[test]
fn rotated_fitv_and_fith_only_set_the_available_vertical_coordinate() {
    let annotations = [
        annot("/Dest [4 0 R /FitV 80]"),
        annot("/Dest [4 0 R /FitBV 120]"),
        annot("/Dest [4 0 R /FitH 450]"),
    ]
    .join(" ");
    let pdf = document("", "", "/Rotate 90", &annotations, &[]);
    let links = page_links(&pdf, 0).unwrap();
    assert_eq!(
        links
            .iter()
            .map(|link| link.target.clone())
            .collect::<Vec<_>>(),
        vec![
            LinkRef::Page(1, Some(80.0)),
            LinkRef::Page(1, Some(120.0)),
            LinkRef::Page(1, None)
        ]
    );
}

#[test]
fn malformed_links_and_remote_or_launch_actions_do_not_turn_into_local_jumps() {
    let annotations = [
        annot("/Dest (unknown)"),
        annot("/Dest [99 0 R /Fit]"),
        annot("/A << /S /GoToR /F (other.pdf) /D [1 /Fit] >>"),
        annot("/A << /S /Launch /D [4 0 R /Fit] >>"),
        annot("/A << /S /URI /URI (https://example.invalid/test) >>"),
        annot("/Dest [4 0 R /Fit]"),
    ]
    .join(" ");
    let pdf = document("", "", "", &annotations, &[]);
    let links = page_links(&pdf, 0).unwrap();
    assert_eq!(links.len(), 2);
    assert_eq!(
        links[0].target,
        LinkRef::Uri("https://example.invalid/test".into())
    );
    assert_eq!(links[1].target, LinkRef::Page(1, None));
    assert!(page_links(&pdf, 1).unwrap().is_empty());
    assert!(page_links(&pdf, 2).is_err());
}

#[test]
fn cyclic_name_trees_and_aliases_are_bounded_and_valid_siblings_survive() {
    let annotations = [annot("/Dest (loop)"), annot("/Dest (good)")].join(" ");
    let pdf = document(
        "/Names << /Dests 5 0 R >>",
        "",
        "",
        &annotations,
        &[
            "<< /Kids [999 0 R null 5 0 R 6 0 R] >>",
            "<< /Names [(loop) (loop) (good) [4 0 R /Fit]] >>",
        ],
    );
    let links = page_links(&pdf, 0).unwrap();
    assert_eq!(links.len(), 1);
    assert_eq!(links[0].target, LinkRef::Page(1, None));
}

#[test]
fn broken_annotation_references_do_not_hide_later_valid_links() {
    let annotations = format!("999 0 R null 123 {}", annot("/Dest [4 0 R /XYZ 20 450 0]"));
    let pdf = document("", "", "", &annotations, &[]);
    let links = page_links(&pdf, 0).unwrap();
    assert_eq!(links.len(), 1);
    assert_eq!(links[0].target, LinkRef::Page(1, Some(150.0)));
}

#[test]
fn numeric_destinations_are_checked_zero_based_pages_not_object_numbers() {
    let pdf = document("", "", "", &annot("/Dest [1 /Fit]"), &[]);
    assert_eq!(
        page_links(&pdf, 0).unwrap()[0].target,
        LinkRef::Page(1, None)
    );
    for page in ["-1", "4", "0.5"] {
        let pdf = document("", "", "", &annot(&format!("/Dest [{page} /Fit]")), &[]);
        assert!(
            page_links(&pdf, 0).unwrap().is_empty(),
            "invalid page {page}"
        );
    }
}
