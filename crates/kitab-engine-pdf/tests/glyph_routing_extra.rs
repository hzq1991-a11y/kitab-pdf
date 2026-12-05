//! Routing lifetime regressions for independently rendered PDF pages.
//!
//! The fallback snapshots its input on open and deliberately does not observe
//! cancellation after its draw starts. The router must isolate native handles
//! and suppress results that became stale, even for this weaker backend.

use kitab_core::{
    Bitmap, DocInfo, FindHit, FindOptions, Format, Link, OpenError, Permissions, RenderRequest,
    Rendered, SizePt, TextChar,
};
use kitab_engine_pdf::{PdfSceneEngine, RoutingEngine};
use kitab_ui::engine::{DocEngine, DocHandle, Wanted};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

const RED: [u8; 4] = [0, 0, 255, 255];
const BLUE: [u8; 4] = [255, 0, 0, 255];

struct Fixture(PathBuf);

impl Fixture {
    fn new(color: &str) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "kitab-glyph-routing-extra-{}-{}.pdf",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let fixture = Self(path);
        fixture.replace(color);
        fixture
    }

    fn replace(&self, color: &str) {
        // A tiling pattern is deliberately unsupported by the native scene
        // bridge. The independent backend snapshots the ASCII marker instead of
        // rasterizing the pattern.
        let content = format!(
            "% routing-audit-{color}\n/Pattern cs /P scn 0 0 100 80 re f \
             1 0 0 rg BT /F 50 Tf 20 15 Td (H) Tj ET"
        );
        let pattern = "0 0 1 rg 0 0 5 5 re f 1 0 0 rg 5 5 5 5 re f";
        let objects = [
            b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
            b"<< /Type /Pages /Count 1 /Kids [3 0 R] >>".to_vec(),
            b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 80] /Resources << /Font << /F 5 0 R >> /Pattern << /P 6 0 R >> >> /Contents 4 0 R >>".to_vec(),
            format!("<< /Length {} >>\nstream\n{content}\nendstream", content.len()).into_bytes(),
            b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_vec(),
            format!(
                "<< /Type /Pattern /PatternType 1 /PaintType 1 /TilingType 1 \
                 /BBox [0 0 10 10] /XStep 10 /YStep 10 /Resources << >> /Length {} >>\n\
                 stream\n{pattern}\nendstream",
                pattern.len()
            )
            .into_bytes(),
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
        bytes.extend_from_slice(
            format!("xref\n0 {}\n0000000000 65535 f \n", offsets.len()).as_bytes(),
        );
        for offset in &offsets[1..] {
            bytes.extend_from_slice(format!("{offset:010} 00000 n \n").as_bytes());
        }
        bytes.extend_from_slice(
            format!(
                "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF",
                offsets.len()
            )
            .as_bytes(),
        );
        std::fs::write(&self.0, bytes).expect("write isolated routing fixture");
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

struct Gate {
    entered: Mutex<Option<mpsc::Sender<()>>>,
    release: Mutex<mpsc::Receiver<()>>,
}

impl Gate {
    fn new() -> (Arc<Self>, mpsc::Receiver<()>, mpsc::Sender<()>) {
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        (
            Arc::new(Self {
                entered: Mutex::new(Some(entered_tx)),
                release: Mutex::new(release_rx),
            }),
            entered_rx,
            release_tx,
        )
    }

    fn reach(&self) {
        if let Some(sender) = self.entered.lock().unwrap().take() {
            let _ = sender.send(());
        }
        self.release
            .lock()
            .unwrap()
            .recv_timeout(Duration::from_secs(10))
            .expect("the test must release the fallback gate");
    }
}

#[derive(Clone, Debug)]
struct OpenCall {
    handle: DocHandle,
    password: Option<String>,
}

#[derive(Default)]
struct State {
    next: AtomicU64,
    documents: Mutex<HashMap<DocHandle, [u8; 4]>>,
    opened: Mutex<Vec<OpenCall>>,
    closed: Mutex<Vec<DocHandle>>,
    rendered: Mutex<Vec<DocHandle>>,
    open_gate: Mutex<Option<Arc<Gate>>>,
    render_gate: Mutex<Option<Arc<Gate>>>,
    fail_next_open: AtomicBool,
}

#[derive(Clone, Default)]
struct SnapshotEngine(Arc<State>);

impl SnapshotEngine {
    fn live_documents(&self) -> usize {
        self.0.documents.lock().unwrap().len()
    }
}

impl DocEngine for SnapshotEngine {
    fn open(&self, path: &Path, password: Option<&str>) -> Result<(DocHandle, DocInfo), OpenError> {
        let bytes = std::fs::read(path).map_err(|error| OpenError::Failed(error.to_string()))?;
        let gate = self.0.open_gate.lock().unwrap().take();
        if let Some(gate) = gate {
            gate.reach();
        }
        if self.0.fail_next_open.swap(false, Ordering::AcqRel) {
            return Err(OpenError::Failed("injected fallback open failure".into()));
        }
        let red = bytes
            .windows(b"routing-audit-red".len())
            .any(|window| window == b"routing-audit-red");
        let color = if red { RED } else { BLUE };
        let handle = self.0.next.fetch_add(1, Ordering::Relaxed) + 1;
        self.0.documents.lock().unwrap().insert(handle, color);
        self.0.opened.lock().unwrap().push(OpenCall {
            handle,
            password: password.map(str::to_owned),
        });
        Ok((
            handle,
            DocInfo {
                format: Format::Pdf,
                title: None,
                author: None,
                page_count: 1,
                page_sizes: vec![SizePt { w: 100.0, h: 80.0 }],
                outline: Vec::new(),
                permissions: Permissions::default(),
                encryption: None,
                repaired: false,
                reflowable: false,
                right_to_left: false,
                page_labels: None,
            },
        ))
    }

    fn render(&self, doc: DocHandle, _req: RenderRequest) -> Result<Option<Bitmap>, String> {
        let color = self
            .0
            .documents
            .lock()
            .unwrap()
            .get(&doc)
            .copied()
            .ok_or_else(|| "fallback document is closed".to_string())?;
        self.0.rendered.lock().unwrap().push(doc);
        let gate = self.0.render_gate.lock().unwrap().take();
        if let Some(gate) = gate {
            // No state mutex is held here, so close() can complete while the
            // already-started draw still owns its independent color snapshot.
            gate.reach();
        }
        Ok(Some(Bitmap {
            width: 4,
            height: 4,
            bgra: color.repeat(16),
        }))
    }

    fn set_generation(&self, _doc: DocHandle, _generation: u64) {}
    fn links(&self, _doc: DocHandle, _page: u32) -> Vec<Link> {
        Vec::new()
    }
    fn find(
        &self,
        _doc: DocHandle,
        _query: &str,
        _options: FindOptions,
        _on_hit: &mut dyn FnMut(FindHit) -> bool,
    ) {
    }
    fn find_page(
        &self,
        _doc: DocHandle,
        _page: u32,
        _query: &str,
        _options: FindOptions,
    ) -> Vec<FindHit> {
        Vec::new()
    }
    fn page_chars(&self, _doc: DocHandle, _page: u32) -> Vec<TextChar> {
        Vec::new()
    }
    fn page_text(&self, _doc: DocHandle, _page: u32) -> Option<String> {
        None
    }
    fn extract_pages(
        &self,
        _src: &Path,
        _password: Option<&str>,
        _pages: &[u32],
        _out: &Path,
    ) -> Result<(), String> {
        Ok(())
    }
    fn merge(&self, _inputs: &[(PathBuf, Option<String>)], _out: &Path) -> Result<u32, String> {
        Ok(0)
    }
    fn close(&self, doc: DocHandle) {
        self.0.documents.lock().unwrap().remove(&doc);
        self.0.closed.lock().unwrap().push(doc);
    }
}

fn request() -> RenderRequest {
    RenderRequest {
        page: 0,
        scale: 1.0,
        rotation: 0,
        tile: None,
        generation: 0,
    }
}

fn selected_render(
    engine: &RoutingEngine<SnapshotEngine>,
    doc: DocHandle,
    req: RenderRequest,
    wanted: Wanted,
    shared: bool,
) -> Result<Option<Bitmap>, String> {
    if shared {
        match engine.render_shared_when(doc, req, wanted)? {
            Some(Rendered::Bytes(bitmap)) => Ok(Some(bitmap)),
            Some(Rendered::Shared(_)) => {
                Err("rejected native scene published a GPU texture".into())
            }
            None => Ok(None),
        }
    } else {
        engine.render_when(doc, req, wanted)
    }
}

fn assert_color(bitmap: &Bitmap, color: [u8; 4]) {
    assert_eq!(
        (bitmap.width, bitmap.height),
        (4, 4),
        "must route through the independent renderer"
    );
    assert!(
        bitmap
            .bgra
            .chunks_exact(4)
            .all(|pixel| pixel == color.as_slice())
    );
}

#[test]
fn same_path_reopen_uses_fresh_fallback_and_releases_the_old_handle() {
    let input = Fixture::new("red");
    let fallback = SnapshotEngine::default();
    let routed = RoutingEngine::new(PdfSceneEngine::new(), fallback.clone());
    let (first, _) = routed.open(&input.0, None).unwrap();
    assert_color(&routed.render(first, request()).unwrap().unwrap(), RED);
    routed.close(first);
    assert_eq!(
        fallback.live_documents(),
        0,
        "closing a PDF must close its lazy fallback"
    );

    input.replace("blue");
    let (second, _) = routed.open(&input.0, None).unwrap();
    assert_ne!(first, second);
    assert_color(&routed.render(second, request()).unwrap().unwrap(), BLUE);
    routed.close(second);
    assert_eq!(fallback.live_documents(), 0);
}

#[test]
fn simultaneous_native_handles_for_the_same_path_keep_separate_fallbacks() {
    let input = Fixture::new("red");
    let fallback = SnapshotEngine::default();
    let routed = RoutingEngine::new(PdfSceneEngine::new(), fallback.clone());
    let (first, _) = routed.open(&input.0, None).unwrap();
    assert_color(&routed.render(first, request()).unwrap().unwrap(), RED);

    input.replace("blue");
    let (second, _) = routed.open(&input.0, None).unwrap();
    assert_color(&routed.render(second, request()).unwrap().unwrap(), BLUE);
    assert_eq!(fallback.live_documents(), 2);
    let handles = fallback.0.rendered.lock().unwrap().clone();
    assert_ne!(
        handles[0], handles[1],
        "native handles must not share path-keyed fallback state"
    );

    routed.close(first);
    assert_eq!(fallback.live_documents(), 1);
    assert_color(&routed.render(second, request()).unwrap().unwrap(), BLUE);
    routed.close(second);
    assert_eq!(fallback.live_documents(), 0);
}

#[test]
fn lazy_fallback_keeps_the_password_passed_to_native_open() {
    let input = Fixture::new("red");
    let fallback = SnapshotEngine::default();
    let routed = RoutingEngine::new(PdfSceneEngine::new(), fallback.clone());
    // An unencrypted PDF accepts a supplied password too. This isolates password
    // retention and forwarding from the independent backend's cryptography.
    let (doc, _) = routed.open(&input.0, Some("original-password")).unwrap();
    assert_color(&routed.render(doc, request()).unwrap().unwrap(), RED);
    let opened = fallback.0.opened.lock().unwrap().clone();
    assert_eq!(
        opened.len(),
        2,
        "metadata open plus one lazy rendering open"
    );
    assert!(
        opened
            .iter()
            .all(|call| call.password.as_deref() == Some("original-password"))
    );
    assert_ne!(opened[0].handle, opened[1].handle);
    routed.close(doc);
    assert_eq!(fallback.live_documents(), 0);
}

#[test]
fn cancelled_and_stale_requests_do_not_open_or_draw_a_fallback() {
    for shared in [false, true] {
        let input = Fixture::new("red");
        let fallback = SnapshotEngine::default();
        let routed = RoutingEngine::new(PdfSceneEngine::new(), fallback.clone());
        let (doc, _) = routed.open(&input.0, None).unwrap();
        let before = fallback.0.opened.lock().unwrap().len();
        assert!(
            selected_render(&routed, doc, request(), Arc::new(|| false), shared)
                .unwrap()
                .is_none()
        );
        routed.set_generation(doc, 5);
        assert!(
            selected_render(
                &routed,
                doc,
                RenderRequest {
                    generation: 4,
                    ..request()
                },
                Arc::new(|| true),
                shared
            )
            .unwrap()
            .is_none()
        );
        assert_eq!(fallback.0.opened.lock().unwrap().len(), before);
        assert!(fallback.0.rendered.lock().unwrap().is_empty());
        routed.close(doc);
    }
}

#[derive(Clone, Copy, Debug)]
enum Expiration {
    Cancel,
    Generation,
    Close,
}

#[test]
fn fallback_results_are_discarded_after_cancel_generation_or_close() {
    for shared in [false, true] {
        for expiration in [
            Expiration::Cancel,
            Expiration::Generation,
            Expiration::Close,
        ] {
            let input = Fixture::new("red");
            let fallback = SnapshotEngine::default();
            let routed = Arc::new(RoutingEngine::new(PdfSceneEngine::new(), fallback.clone()));
            let (doc, _) = routed.open(&input.0, None).unwrap();
            let (gate, entered, release) = Gate::new();
            *fallback.0.render_gate.lock().unwrap() = Some(gate);
            let enabled = Arc::new(AtomicBool::new(true));
            let flag = Arc::clone(&enabled);
            let worker_engine = Arc::clone(&routed);
            let worker = std::thread::spawn(move || {
                selected_render(
                    &worker_engine,
                    doc,
                    request(),
                    Arc::new(move || flag.load(Ordering::Acquire)),
                    shared,
                )
            });
            let reached = entered.recv_timeout(Duration::from_secs(5)).is_ok();
            if reached {
                match expiration {
                    Expiration::Cancel => enabled.store(false, Ordering::Release),
                    Expiration::Generation => routed.set_generation(doc, 1),
                    Expiration::Close => routed.close(doc),
                }
            }
            let _ = release.send(());
            let result = worker.join().expect("fallback worker must not panic");
            assert!(
                reached,
                "fallback render did not reach its deterministic gate"
            );
            assert!(
                result.unwrap().is_none(),
                "{expiration:?}, shared={shared}: stale fallback pixels escaped"
            );
            if !matches!(expiration, Expiration::Close) {
                routed.close(doc);
            }
            assert_eq!(fallback.live_documents(), 0);
        }
    }
}

#[test]
fn cancellation_during_failed_lazy_open_is_not_reported_as_render_failure() {
    for shared in [false, true] {
        let input = Fixture::new("red");
        let fallback = SnapshotEngine::default();
        let routed = Arc::new(RoutingEngine::new(PdfSceneEngine::new(), fallback.clone()));
        let (doc, _) = routed.open(&input.0, None).unwrap();
        let (gate, entered, release) = Gate::new();
        *fallback.0.open_gate.lock().unwrap() = Some(gate);
        fallback.0.fail_next_open.store(true, Ordering::Release);
        let enabled = Arc::new(AtomicBool::new(true));
        let flag = Arc::clone(&enabled);
        let worker_engine = Arc::clone(&routed);
        let worker = std::thread::spawn(move || {
            selected_render(
                &worker_engine,
                doc,
                request(),
                Arc::new(move || flag.load(Ordering::Acquire)),
                shared,
            )
        });
        let reached = entered.recv_timeout(Duration::from_secs(5)).is_ok();
        enabled.store(false, Ordering::Release);
        let _ = release.send(());
        let result = worker.join().expect("fallback worker must not panic");
        assert!(
            reached,
            "fallback open did not reach its deterministic gate"
        );
        assert!(
            result.unwrap().is_none(),
            "cancelled lazy-open failure must not increment failure/retry state"
        );
        assert!(fallback.0.rendered.lock().unwrap().is_empty());
        routed.close(doc);
        assert_eq!(fallback.live_documents(), 0);
    }
}
