#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

//! Kitab Reader's real UI, wired to the hayro scene engine instead of MuPDF.
//!
//! This binary is the end-to-end proof of the P1.5 integration: it builds the same
//! `kitab-ui` shell and reader people use, hands it a `DocEngine` implemented on top of
//! `kitab-pdf-scene`, and opens a PDF. No MuPDF is linked, so it builds where `mupdf-sys`
//! cannot (a sandboxed MSBuild, for instance).

use gpui::{App, Application};
use kitab_core::{DocInfo, ReadingState};
use kitab_engine_mupdf::MupdfEngine;
use kitab_engine_pdf::{PdfSceneEngine, RoutingEngine};
use kitab_ui::library::{RecentItem, SessionTab};
use kitab_ui::{DocEngine, Library, Settings};
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// A library that remembers nothing: enough for the reader's own tabs and recents.
#[derive(Default)]
struct MemoryLibrary;

impl Library for MemoryLibrary {
    fn opened(&self, _path: &Path, _info: &DocInfo) -> Option<ReadingState> {
        None
    }

    fn save_state(&self, _path: &Path, _state: ReadingState) {}

    fn recent(&self, _limit: usize) -> Vec<RecentItem> {
        Vec::new()
    }

    fn save_session(&self, _tabs: Vec<SessionTab>) {}

    fn end_session(&self) {}

    fn last_session(&self) -> Vec<SessionTab> {
        Vec::new()
    }
}

fn main() {
    // No arguments is a normal start: the shell shows its home screen and the user opens a
    // file from there. Extra arguments are ignored beyond the first, because this build
    // opens one document at a time.
    let mut files: Vec<PathBuf> = std::env::args_os().skip(1).map(PathBuf::from).collect();
    files.truncate(1);

    let app = Application::new().with_assets(kitab_ui::Assets);
    app.run(move |cx: &mut App| {
        // PDFs go through hayro's scene compiler; pages whose widget appearances it cannot
        // draw (form fields, annotations) are rendered by MuPDF instead (decisions D14).
        let engine: Arc<dyn DocEngine> =
            Arc::new(RoutingEngine::new(PdfSceneEngine::new(), MupdfEngine::default_threads()));
        let library: Arc<dyn Library> = Arc::new(MemoryLibrary);
        let settings = Settings::default();
        let theme = kitab_theme::builtin(&settings.theme)
            .or_else(|_| kitab_theme::builtin(kitab_theme::BUILTIN_IDS[0]))
            .expect("a built-in theme loads");
        let save_settings: Arc<dyn Fn(String) + Send + Sync> = Arc::new(|_json: String| {});
        let files = files.clone();
        if !kitab_ui::open_main_window(cx, engine, library, theme, settings, save_settings, files) {
            eprintln!("could not open the window");
            std::process::exit(1);
        }
    });
}
