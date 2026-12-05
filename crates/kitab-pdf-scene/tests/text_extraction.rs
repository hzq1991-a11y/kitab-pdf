use kitab_pdf_scene::hayro_syntax::Pdf;
use kitab_pdf_scene::text::{LinkRef, extract_text, page_links};
use std::path::{Path, PathBuf};

fn fixture(name: &str) -> Option<PathBuf> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../../spike/kitab/tests/fixtures/pdf")
        .join(name);
    path.is_file().then_some(path)
}

fn text_of(pdf: &Pdf, page: usize) -> String {
    let mut chars = extract_text(pdf, page).unwrap();
    chars.sort_by(|a, b| a.line.cmp(&b.line).then(a.x.total_cmp(&b.x)));
    let mut out = String::new();
    let mut line = 0;
    for ch in chars {
        if ch.line != line {
            out.push('\n');
            line = ch.line;
        }
        out.push(ch.ch);
    }
    out
}

#[test]
fn extracts_text_from_a_text_page() {
    let Some(path) = fixture("01-text-outline.pdf") else {
        return;
    };
    let pdf = Pdf::new(std::fs::read(&path).unwrap()).unwrap();
    let raw = extract_text(&pdf, 0).unwrap();
    eprintln!(
        "chars={} first={:?}",
        raw.len(),
        raw.iter()
            .take(24)
            .map(|c| (c.ch, c.x as i32, c.y as i32, c.w as i32))
            .collect::<Vec<_>>()
    );
    let text = text_of(&pdf, 0);
    assert!(text.contains("Chapter 1"), "missing heading: {text:.200}");
    assert!(text.contains("kitab-needle-01"), "missing needle");
    let lines: usize = extract_text(&pdf, 0)
        .unwrap()
        .iter()
        .map(|c| c.line)
        .max()
        .unwrap_or(0) as usize;
    assert!(lines > 5 && lines < 60, "unexpected line count {lines}");
}

#[test]
fn finds_uri_and_internal_links() {
    let Some(path) = fixture("01-text-outline.pdf") else {
        return;
    };
    let pdf = Pdf::new(std::fs::read(&path).unwrap()).unwrap();
    let links = page_links(&pdf, 0).unwrap();
    assert!(
        links.iter().any(
            |link| matches!(&link.target, LinkRef::Uri(uri) if uri.contains("example.invalid"))
        ),
        "no URI link: {links:?}"
    );
    assert!(
        links
            .iter()
            .any(|link| matches!(&link.target, LinkRef::Page(..))),
        "no internal link: {links:?}"
    );
}

#[test]
fn keeps_non_latin_text() {
    let Some(path) = fixture("07-unicode-rtl.pdf") else {
        return;
    };
    let pdf = Pdf::new(std::fs::read(&path).unwrap()).unwrap();
    let chars = extract_text(&pdf, 0).unwrap();
    let text: String = chars.iter().map(|c| c.ch).collect();
    assert!(
        text.chars()
            .any(|ch| ('\u{0900}'..='\u{097f}').contains(&ch)),
        "no Devanagari: {text:.120}"
    );
    assert!(
        text.chars()
            .any(|ch| ('\u{4e00}'..='\u{9fff}').contains(&ch)),
        "no CJK"
    );
}
