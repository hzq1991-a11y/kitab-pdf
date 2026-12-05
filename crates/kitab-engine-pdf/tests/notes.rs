//! The same link/character/note APIs the reader's floating cards use.
use kitab_core::LinkTarget;
use kitab_core::notes::{is_note_mark, pdf_note_text, text_in};
use kitab_engine_mupdf::MupdfEngine;
use kitab_engine_pdf::{PdfSceneEngine, RoutingEngine};
use kitab_ui::engine::DocEngine;
use std::path::{Path, PathBuf};

fn zzz4() -> Option<PathBuf> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../ZZZ4.pdf");
    if !path.is_file() {
        eprintln!("ZZZ4 manual fixture unavailable: {}", path.display());
        return None;
    }
    Some(path)
}

#[test]
fn zzz4_all_twenty_references_are_complete_and_stay_in_their_column() {
    let Some(path) = zzz4() else {
        return;
    };
    let engine = RoutingEngine::new(PdfSceneEngine::new(), MupdfEngine::new(1));
    let (doc, info) = engine.open(&path, None).unwrap();
    assert_eq!(info.page_count, 17);
    let chars = engine.page_chars(doc, 16);
    let endings = [
        "1991",
        "1994",
        "2016",
        "239-362",
        "010101",
        "101",
        "043327",
        "032144",
        "044106",
        "886",
        "041051",
        "2604.00606",
        "012140",
        "2607.19861",
        "2610.28031",
        "1956",
        "053009",
        "200604",
        "1775",
        "10.5281/zenodo.23938787",
    ];
    for (index, ending) in endings.iter().enumerate() {
        let number = index + 1;
        let note = pdf_note_text(&chars, None, Some(&number.to_string()), 700);
        assert!(
            note.starts_with(&format!("[{number}]")),
            "reference {number}: {note}"
        );
        let compact: String = note.chars().filter(|c| !c.is_whitespace()).collect();
        assert!(
            compact.contains(ending),
            "reference {number} is truncated or corrupt: {note}"
        );
        for other in 1..=20 {
            if number != other {
                assert!(
                    !note.contains(&format!("[{other}]")),
                    "reference {number} includes {other}: {note}"
                );
            }
        }
    }
    engine.close(doc);
}

#[test]
fn zzz4_citation_clicks_match_their_entry_and_equations_do_not_open_notes() {
    let Some(path) = zzz4() else {
        return;
    };
    let engine = RoutingEngine::new(PdfSceneEngine::new(), MupdfEngine::new(1));
    let (doc, info) = engine.open(&path, None).unwrap();
    let mut checked = 0;
    let mut non_notes = 0;
    for page in 0..info.page_count {
        let source = engine.page_chars(doc, page);
        for link in engine.links(doc, page) {
            let LinkTarget::Page { page: target, y } = link.target else {
                continue;
            };
            let mark = text_in(&source, link.rect);
            if !is_note_mark(&mark) {
                continue;
            }
            let text = engine.note_text(doc, page, &link, &mark, 700);
            if target == 16 {
                assert!(
                    text.starts_with(&format!("[{}]", mark.trim())),
                    "mark {mark}, y={y:?}: {text}"
                );
                checked += 1;
            } else {
                assert!(
                    text.is_empty(),
                    "page {} mark {mark}: an equation or section must follow its link: {text}",
                    page + 1
                );
                non_notes += 1;
            }
        }
    }
    assert_eq!(checked, 29, "all resolved numeric citation links in ZZZ4");
    assert_eq!(
        non_notes, 61,
        "all other numeric and roman link labels in ZZZ4"
    );
    engine.close(doc);
}

#[test]
fn epub_footnotes_keep_their_existing_text() {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../../spike/kitab/tests/fixtures/epub/03-footnotes-images.epub");
    assert!(path.is_file(), "missing EPUB fixture: {}", path.display());
    let engine = RoutingEngine::new(PdfSceneEngine::new(), MupdfEngine::new(1));
    let (doc, info) = engine.open(&path, None).unwrap();
    let mut notes = Vec::new();
    for page in 0..info.page_count {
        let source = engine.page_chars(doc, page);
        for link in engine.links(doc, page) {
            let LinkTarget::Page { .. } = link.target else {
                continue;
            };
            let mark = text_in(&source, link.rect);
            if is_note_mark(&mark) {
                notes.push(engine.note_text(doc, page, &link, &mark, 700));
            }
        }
    }
    notes.sort();
    assert_eq!(
        notes,
        [
            "1. The first footnote, shown as a popover.",
            "2. The second footnote."
        ]
    );
    engine.close(doc);
}
