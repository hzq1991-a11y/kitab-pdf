//! Upgrade behavior through the same router and MuPDF adapter as the app.
//! Small PDFs are generated here so these tests never silently skip a fixture.

use kitab_core::{AnnotEdit, RenderRequest};
use kitab_engine_mupdf::MupdfEngine;
use kitab_engine_pdf::{PdfSceneEngine, RoutingEngine};
use kitab_ui::engine::{DocEngine, PageOp, Wanted};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, mpsc};

struct TestDir(PathBuf);

impl TestDir {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "kitab-upgrade-write-tests-{}-{id}",
            std::process::id()
        ));
        std::fs::create_dir_all(&path).expect("test directory");
        Self(path)
    }

    fn file(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Three distinct pages plus a note authored outside Kitab, with a valid xref.
fn source_pdf(path: &Path) {
    let stream = |text: &str| {
        let content = format!("BT /F1 12 Tf 20 100 Td ({text}) Tj ET\n");
        format!(
            "<< /Length {} >>\nstream\n{content}endstream",
            content.len()
        )
    };
    let objects = [
        "<< /Type /Catalog /Pages 2 0 R >>".to_string(),
        "<< /Type /Pages /Kids [3 0 R 5 0 R 7 0 R] /Count 3 >>".to_string(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 120 200] /Resources << /Font << /F1 9 0 R >> >> /Contents 4 0 R /Annots [10 0 R] >>".to_string(),
        stream("First original page"),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 160 240] /Resources << /Font << /F1 9 0 R >> >> /Contents 6 0 R >>".to_string(),
        stream("Second original page"),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 180 280] /Resources << /Font << /F1 9 0 R >> >> /Contents 8 0 R >>".to_string(),
        stream("Third original page"),
        "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_string(),
        "<< /Type /Annot /Subtype /Text /P 3 0 R /Rect [20 30 40 50] /Contents (Original external note) /T (Other reader) /F 4 >>".to_string(),
    ];
    let mut pdf = b"%PDF-1.7\n".to_vec();
    let mut offsets = vec![0];
    for (index, object) in objects.iter().enumerate() {
        offsets.push(pdf.len());
        pdf.extend_from_slice(format!("{} 0 obj\n{object}\nendobj\n", index + 1).as_bytes());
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
    std::fs::write(path, pdf).expect("source PDF");
}

fn router() -> RoutingEngine<MupdfEngine> {
    RoutingEngine::new(PdfSceneEngine::new(), MupdfEngine::new(1))
}

#[test]
fn arrange_routes_order_rotation_and_deletion_to_mupdf() {
    let dir = TestDir::new();
    let src = dir.file("original.pdf");
    let out = dir.file("arranged.pdf");
    source_pdf(&src);
    let before = std::fs::read(&src).unwrap();
    let engine = router();
    let result = engine.page_tool(&src, None, &PageOp::Arrange(vec![(2, 90), (0, 180)]), &out);
    assert_eq!(result.as_deref(), Ok("Saved 2 pages"));
    let reader = MupdfEngine::new(1);
    let (doc, info) = reader.open(&out, None).expect("reopen arranged PDF");
    assert_eq!(info.page_count, 2, "an omitted page must be deleted");
    assert!(
        reader
            .page_text(doc, 0)
            .unwrap()
            .contains("Third original page")
    );
    assert!(
        reader
            .page_text(doc, 1)
            .unwrap()
            .contains("First original page")
    );
    assert_eq!((info.page_sizes[0].w, info.page_sizes[0].h), (280.0, 180.0));
    assert_eq!((info.page_sizes[1].w, info.page_sizes[1].h), (120.0, 200.0));
    reader.close(doc);
    assert_eq!(
        std::fs::read(&src).unwrap(),
        before,
        "source remains intact"
    );
    assert!(
        engine
            .page_tool(
                &src,
                None,
                &PageOp::Arrange(vec![(0, 45)]),
                &dir.file("bad-turn.pdf")
            )
            .is_err()
    );
    assert!(
        engine
            .page_tool(
                &src,
                None,
                &PageOp::Arrange(vec![(3, 0)]),
                &dir.file("bad-page.pdf")
            )
            .is_err()
    );
    assert!(!dir.file("bad-turn.pdf").exists());
    assert!(!dir.file("bad-page.pdf").exists());
}

#[test]
fn original_annotation_text_saves_in_place_and_survives_reopen() {
    let dir = TestDir::new();
    let src = dir.file("external-note.pdf");
    source_pdf(&src);
    let engine = router();
    let (doc, _) = engine.open(&src, None).expect("open original PDF");
    // This also lazily opens the router's fallback handle. The in-place save
    // must close it before replacing the source file on Windows.
    let annotations = engine.annotations(doc);
    assert_eq!(annotations.len(), 1);
    let original = &annotations[0];
    assert_eq!(original.text.as_deref(), Some("Original external note"));
    let edits = [
        AnnotEdit::Text {
            page: original.page,
            index: original.index,
            text: "First edit".into(),
        },
        AnnotEdit::Text {
            page: original.page,
            index: original.index,
            text: "Edited existing note".into(),
        },
    ];
    assert_eq!(
        engine
            .write_marks(&src, None, &[], &edits, &src)
            .expect("save in place"),
        1
    );
    engine.close(doc);
    let (reopened, _) = engine.open(&src, None).expect("reopen saved PDF");
    let saved = engine.annotations(reopened);
    assert_eq!(
        saved.len(),
        1,
        "edit the annotation instead of adding another"
    );
    assert_eq!(saved[0].kind, original.kind);
    assert_eq!(saved[0].rect, original.rect);
    assert_eq!(saved[0].text.as_deref(), Some("Edited existing note"));
    engine.release_extra(reopened);
    engine.close(reopened);
    // A new adapter instance must see the on-disk change too.
    let reader = MupdfEngine::new(1);
    let (fresh, _) = reader.open(&src, None).expect("fresh adapter");
    assert_eq!(
        reader.annotations(fresh)[0].text.as_deref(),
        Some("Edited existing note")
    );
    reader.close(fresh);
}

#[test]
fn mupdf_adapter_reports_active_worker_rendering() {
    let dir = TestDir::new();
    let src = dir.file("rendering.pdf");
    source_pdf(&src);
    let adapter = Arc::new(MupdfEngine::new(1));
    let (doc, _) = adapter.open(&src, None).expect("open source");
    assert!(!adapter.rendering());
    let gate = Arc::new((Mutex::new(false), Condvar::new()));
    let calls = Arc::new(AtomicU64::new(0));
    let (entered_tx, entered_rx) = mpsc::channel();
    let wanted: Wanted = {
        let gate = Arc::clone(&gate);
        let calls = Arc::clone(&calls);
        Arc::new(move || {
            // The initial check happens before queueing. The second is on
            // the worker, after MuPDF has incremented its render counter.
            if calls.fetch_add(1, Ordering::Relaxed) == 1 {
                let _ = entered_tx.send(());
                let (released, wake) = &*gate;
                let mut released = released.lock().unwrap();
                while !*released {
                    released = wake.wait(released).unwrap();
                }
            }
            true
        })
    };
    let worker_adapter = Arc::clone(&adapter);
    let worker = std::thread::spawn(move || {
        worker_adapter.render_when(
            doc,
            RenderRequest {
                page: 0,
                scale: 0.25,
                rotation: 0,
                tile: None,
                generation: 0,
            },
            wanted,
        )
    });
    let entered = entered_rx
        .recv_timeout(std::time::Duration::from_secs(5))
        .is_ok();
    let busy = adapter.rendering();
    let (released, wake) = &*gate;
    *released.lock().unwrap() = true;
    wake.notify_all();
    let rendered = worker.join();
    assert!(entered, "the render must reach the MuPDF worker");
    assert!(busy, "adapter must forward the inner busy state");
    assert!(rendered.unwrap().unwrap().is_some());
    assert!(!adapter.rendering());
    adapter.close(doc);
}
