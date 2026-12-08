//! Exercise the actual PDF metadata path with independently encoded outline titles.
use kitab_engine_mupdf::MupdfEngine;
use kitab_engine_pdf::{PdfSceneEngine, RoutingEngine};
use kitab_ui::DocEngine;
use std::path::Path;

/// MuPDF can release a document's file a moment after `close`, and on Windows
/// deleting any earlier fails with ERROR_SHARING_VIOLATION (32). Under a busy
/// test run that moment outlives the call. Wait for the release; a handle that
/// never goes away still fails here, so this cannot hide a leak.
fn remove_when_released(path: &Path) {
    for _ in 0..100 {
        match std::fs::remove_file(path) {
            Ok(()) => return,
            Err(e) if e.raw_os_error() == Some(32) => {
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            Err(e) => panic!("cannot remove {}: {e}", path.display()),
        }
    }
    std::fs::remove_file(path).unwrap();
}

fn utf16(text: &str, little: bool) -> Vec<u8> {
    let mut bytes = if little {
        vec![255, 254]
    } else {
        vec![254, 255]
    };
    for unit in text.encode_utf16() {
        bytes.extend(if little {
            unit.to_le_bytes()
        } else {
            unit.to_be_bytes()
        });
    }
    bytes
}

fn fixture(titles: &[Vec<u8>]) -> Vec<u8> {
    let mut objects = vec![
        "<< /Type /Catalog /Pages 2 0 R /Outlines 4 0 R >>".to_owned(),
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_owned(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 100] >>".to_owned(),
        format!(
            "<< /Type /Outlines /First 5 0 R /Last {} 0 R >>",
            titles.len() + 4
        ),
    ];
    for (i, title) in titles.iter().enumerate() {
        use std::fmt::Write as _;
        let mut hex = String::new();
        for byte in title {
            write!(hex, "{byte:02X}").unwrap();
        }
        let next = if i + 1 < titles.len() {
            format!("/Next {} 0 R", i + 6)
        } else {
            String::new()
        };
        objects.push(format!(
            "<< /Title <{hex}> /Parent 4 0 R /Dest [3 0 R /Fit] {next} >>"
        ));
    }
    let mut pdf = b"%PDF-1.7\n".to_vec();
    let mut offsets = vec![0];
    for (i, object) in objects.iter().enumerate() {
        offsets.push(pdf.len());
        pdf.extend_from_slice(format!("{} 0 obj\n{object}\nendobj\n", i + 1).as_bytes());
    }
    let xref = pdf.len();
    pdf.extend_from_slice(format!("xref\n0 {}\n0000000000 65535 f \n", offsets.len()).as_bytes());
    for offset in offsets.iter().skip(1) {
        pdf.extend_from_slice(format!("{offset:010} 00000 n \n").as_bytes());
    }
    pdf.extend_from_slice(
        format!(
            "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n",
            offsets.len()
        )
        .as_bytes(),
    );
    pdf
}

#[test]
fn outline_nuls_do_not_become_replacement_characters_or_truncate_titles() {
    let cases = [
        (utf16("封面\0", false), "封面"),
        (utf16("第一章　原子物理学\0", false), "第一章　原子物理学"),
        (utf16("A\0中\0𠮷😀\0", true), "A中𠮷😀"),
        (utf16("A�B\0", false), "A�B"),
        (utf16("合法��字符", false), "合法��字符"),
        (
            [b"\xef\xbb\xbf".as_slice(), "α\0中文\0".as_bytes()].concat(),
            "α中文",
        ),
        (b"ABC\0DEF\0".to_vec(), "ABCDEF"),
        (vec![0x80, 0, 0xa0, 0x95, 0], "•€Ł"),
        (utf16("    §1.1　发展概况", false), "    §1.1　发展概况"),
        (vec![0xfe, 0xff, 0, 0, 0, 0], ""),
    ];
    let path = std::env::temp_dir().join(format!("kitab-outline-nuls-{}.pdf", std::process::id()));
    std::fs::write(
        &path,
        fixture(&cases.iter().map(|c| c.0.clone()).collect::<Vec<_>>()),
    )
    .unwrap();
    let original = MupdfEngine::new(1);
    let router = RoutingEngine::new(PdfSceneEngine::new(), MupdfEngine::new(1));
    for engine in [&original as &dyn DocEngine, &router as &dyn DocEngine] {
        let (id, info) = engine.open(&path, None).unwrap();
        engine.close(id);
        assert_eq!(info.outline.len(), cases.len());
        for (item, (_, expected)) in info.outline.iter().zip(&cases) {
            assert_eq!(&item.title, expected);
            assert_eq!(item.page, Some(0));
        }
    }
    remove_when_released(&path);
}

#[test]
fn real_atomic_physics_outline_has_199_clean_titles() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../..");
    let path = root.join("现代物理基础丛书_12_高等原子分子物理学_第二版_徐克尊_2006.pdf");
    if !path.is_file() {
        return;
    } // Copyrighted local corpus is not distributed.
    let router = RoutingEngine::new(PdfSceneEngine::new(), MupdfEngine::new(1));
    let (id, info) = router.open(&path, None).unwrap();
    router.close(id);
    assert_eq!(info.page_count, 430);
    assert_eq!(info.outline.len(), 199);
    let expected_path = root.join("spike/results/outline-d53-20261207/expected-titles.tsv");
    // The PDF is local-only; when it is present its independent oracle must be
    // too, so a missing TSV cannot silently downgrade this to a length check.
    let expected = std::fs::read_to_string(&expected_path)
        .unwrap_or_else(|e| panic!("cannot read {}: {e}", expected_path.display()));
    assert_eq!(expected.lines().count(), info.outline.len());
    for (item, line) in info.outline.iter().zip(expected.lines()) {
        let (page, title) = line.split_once('\t').unwrap();
        assert_eq!(item.title, title);
        assert_eq!(item.page, Some(page.parse().unwrap()));
    }
    assert_eq!(info.outline[0].title, "封面");
    assert_eq!(info.outline[5].title, "第一章　原子物理学的主要研究内容");
    assert!(
        info.outline
            .iter()
            .all(|i| !i.title.contains(['\0', '\u{fffd}']))
    );
    assert!(info.outline.iter().all(|i| i.page.is_some_and(|p| p < 430)));
}
