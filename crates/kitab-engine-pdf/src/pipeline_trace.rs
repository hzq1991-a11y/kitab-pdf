//! Opt-in synchronous timings and preparation-memory observations. Disabled calls
//! only read a OnceLock: no clock reads, records or I/O. Declare Trace before
//! engine locks so its buffered write runs after guards are released.
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::Instant;

static OUTPUT: OnceLock<Option<Mutex<File>>> = OnceLock::new();
static NEXT_ID: AtomicU64 = AtomicU64::new(1);
fn output() -> Option<&'static Mutex<File>> {
    OUTPUT
        .get_or_init(|| {
            let path = std::env::var_os("KITAB_PDF_PIPELINE_TRACE")?;
            if path.is_empty() {
                return None;
            }
            OpenOptions::new()
                .create(true)
                .append(true)
                .open(path)
                .ok()
                .map(Mutex::new)
        })
        .as_ref()
}
pub(super) struct Trace(Option<Enabled>);
struct Enabled {
    id: u64,
    ui_id: u64,
    doc: usize,
    page: u32,
    revision: u64,
    parameter: f64,
    scope: &'static str,
    stages: Vec<(&'static str, u128)>,
    memory: Option<(usize, usize, usize, super::work_memory::Snapshot)>,
    bytes: Option<(usize, u128)>,
}
impl Trace {
    pub(super) fn new(
        scope: &'static str,
        doc: &super::Doc,
        page: u32,
        revision: u64,
        parameter: f64,
    ) -> Self {
        Self(output().map(|_| Enabled {
            id: NEXT_ID.fetch_add(1, Ordering::Relaxed),
            ui_id: kitab_ui::render_trace::current_request(),
            doc: std::ptr::from_ref(doc) as usize,
            page,
            revision,
            parameter,
            scope,
            stages: Vec::with_capacity(4),
            memory: None,
            bytes: None,
        }))
    }
    pub(super) fn enabled(&self) -> bool {
        self.0.is_some()
    }
    /// Draw-stage byte admission: reservation size and the time spent waiting.
    pub(super) fn bytes(&mut self, estimate: usize, wait: std::time::Duration) {
        if let Some(enabled) = &mut self.0 {
            enabled.bytes = Some((estimate, wait.as_nanos()));
        }
    }
    pub(super) fn memory(
        &mut self,
        source: usize,
        result: usize,
        estimate: usize,
        snapshot: super::work_memory::Snapshot,
    ) {
        if let Some(enabled) = &mut self.0 {
            enabled.memory = Some((source, result, estimate, snapshot));
        }
    }
    pub(super) fn measure<T>(&mut self, stage: &'static str, work: impl FnOnce() -> T) -> T {
        let Some(enabled) = &mut self.0 else {
            return work();
        };
        let started = Instant::now();
        let result = work();
        enabled.stages.push((stage, started.elapsed().as_nanos()));
        result
    }
    /// Record already-measured work without adding another clock read on the
    /// hot path. With tracing disabled this only inspects the None variant.
    pub(super) fn record(&mut self, stage: &'static str, ns: u128) {
        if let Some(enabled) = &mut self.0 {
            enabled.stages.push((stage, ns));
        }
    }
}
impl Drop for Trace {
    fn drop(&mut self) {
        let Some(e) = &self.0 else { return };
        let mut lines = String::new();
        use std::fmt::Write as _;
        for (stage, ns) in &e.stages {
            let _ = writeln!(
                lines,
                "pipeline id={} ui_id={} doc={:x} page={} revision={} scope={} parameter={} stage={} ns={}",
                e.id, e.ui_id, e.doc, e.page, e.revision, e.scope, e.parameter, stage, ns
            );
        }
        if let Some((source, result, estimate, m)) = e.memory {
            let _ = writeln!(
                lines,
                "pipeline_memory id={} ui_id={} doc={:x} page={} revision={} scope={} source_image_bytes={} result_image_bytes={} area_image_estimate_bytes={} active={} peak_active={} tasks={} output_bytes={} peak_output_bytes={} area_estimate_bytes={} peak_area_estimate_bytes={}",
                e.id,
                e.ui_id,
                e.doc,
                e.page,
                e.revision,
                e.scope,
                source,
                result,
                estimate,
                m.active,
                m.peak_active,
                m.tasks,
                m.output_bytes,
                m.peak_output_bytes,
                m.area_estimate_bytes,
                m.peak_area_estimate_bytes
            );
        }
        if let Some((estimate, wait)) = e.bytes {
            let _ = writeln!(
                lines,
                "pipeline_bytes id={} ui_id={} doc={:x} page={} revision={} scope={} estimate_bytes={} wait_ns={}",
                e.id, e.ui_id, e.doc, e.page, e.revision, e.scope, estimate, wait
            );
        }
        if let Some(file) = output()
            && let Ok(mut file) = file.lock()
        {
            let _ = file.write_all(lines.as_bytes());
        }
    }
}
