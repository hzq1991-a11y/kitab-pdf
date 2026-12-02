#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

//! Kitab Reader's real UI, wired to the hayro scene engine instead of MuPDF.
//!
//! This binary is the end-to-end proof of the P1.5 integration: it builds the same
//! `kitab-ui` shell and reader people use, hands it a `DocEngine` implemented on top of
//! `kitab-pdf-scene`, and opens a PDF. MuPDF is linked only as the per-page fallback and as
//! the writer (annotations, page tools, printing).
//!
//! What the reader keeps between runs (D29): `settings.json` (theme, density, reading
//! preferences) and `library.json` (each document's reading position, the Recent list, the
//! open tabs and bookmarks) in `kitab_os::data_dir()`. Before this, the app used a library
//! that remembered nothing, so every launch started from page 1 with an empty home screen.

use gpui::{App, Application};
use kitab_core::{DocInfo, Format, ReadingState, ZoomMode};
use kitab_engine_mupdf::MupdfEngine;
use kitab_engine_pdf::{PdfSceneEngine, RoutingEngine};
use kitab_ui::library::{RecentItem, SessionTab};
use kitab_ui::{DocEngine, Library, Settings};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

/// Append one milestone to `KITAB_PDF_LOG`, when it is set.
fn write_log(path: &Option<std::ffi::OsString>, line: &str) {
    let Some(path) = path else {
        return;
    };
    use std::io::Write as _;
    if let Ok(mut file) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
        let _ = writeln!(file, "{line}");
    }
}

/// [`write_log`] for code that has no `log_path` at hand (the library runs off the UI thread).
fn trace(line: &str) {
    write_log(&std::env::var_os("KITAB_PDF_LOG"), line);
}

/// Write `text` to `path` through a temporary file, so a crash never leaves half a JSON.
fn write_atomically(path: &Path, text: &str) {
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let tmp = path.with_extension("json.tmp");
    if std::fs::write(&tmp, text).is_ok() {
        let _ = std::fs::rename(&tmp, path);
    }
}

// ── library ─────────────────────────────────────────────────────────────

/// One document's saved state, in the shapes the UI's types take (they carry no serde).
#[derive(Clone)]
struct Entry {
    path: PathBuf,
    title: String,
    author: Option<String>,
    format: Format,
    progress: f32,
    last_opened_ms: i64,
    /// Where the reader was, when it was there.
    state: Option<State>,
}

impl Default for Entry {
    fn default() -> Self {
        Self {
            path: PathBuf::new(),
            title: String::new(),
            author: None,
            // `Format` has no `Default`; a PDF is the only thing this build opens itself.
            format: Format::Pdf,
            progress: 0.0,
            last_opened_ms: 0,
            state: None,
        }
    }
}

#[derive(Clone, Copy)]
struct State {
    page: u32,
    x: f32,
    y: f32,
    zoom: ZoomMode,
    rotation: u16,
}

#[derive(Clone)]
struct Bookmark {
    id: i64,
    page: u32,
    title: String,
}

#[derive(Default)]
struct Db {
    /// Most recently opened first.
    docs: Vec<Entry>,
    session: Vec<SessionTab>,
    bookmarks: HashMap<PathBuf, Vec<Bookmark>>,
    next_id: i64,
}

/// The library behind `library.json`: documents, recent order, session tabs and bookmarks.
struct FileLibrary {
    path: PathBuf,
    db: Mutex<Db>,
    /// Why the file couldn't be read, shown once by the shell.
    problem: Option<String>,
}

impl FileLibrary {
    fn open(path: PathBuf) -> Self {
        trace(&format!("library: opening {:?}", path));
        let (db, problem) = match std::fs::read_to_string(&path) {
            Ok(text) => match from_json(&text) {
                Ok(db) => (db, None),
                Err(error) => (
                    Db {
                        next_id: 1,
                        ..Db::default()
                    },
                    Some(format!("library.json could not be read ({error}); starting empty")),
                ),
            },
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => (
                Db {
                    next_id: 1,
                    ..Db::default()
                },
                None,
            ),
            Err(error) => (
                Db {
                    next_id: 1,
                    ..Db::default()
                },
                Some(format!("library.json could not be read ({error}); starting empty")),
            ),
        };
        Self {
            path,
            db: Mutex::new(db),
            problem,
        }
    }
    fn persist(&self, db: &Db) {
        let json = to_json(db).to_string();
        write_atomically(&self.path, &json);
        trace(&format!(
            "library: wrote {} bytes to {:?}",
            json.len(),
            self.path
        ));
    }

    fn with_db<T>(&self, edit: impl FnOnce(&mut Db) -> T) -> T {
        let mut db = self.db.lock().unwrap_or_else(|poison| poison.into_inner());
        let out = edit(&mut db);
        self.persist(&db);
        out
    }
}

impl Library for FileLibrary {
    fn opened(&self, path: &Path, info: &DocInfo) -> Option<ReadingState> {
        // Stored paths are absolute: the next launch may start in another directory (the
        // shell is often handed `.\book.pdf` relative to wherever the user opened it).
        let path = &canonical(path);
        let now = now_ms();
        let (state, title) = self.with_db(|db| {
            let position = match db.docs.iter().position(|doc| doc.path == *path) {
                Some(index) => index,
                // A new document: keep a state slot, and list it first.
                None => {
                    db.docs.insert(
                        0,
                        Entry {
                            path: path.clone(),
                            ..Entry::default()
                        },
                    );
                    0
                }
            };
            let entry = db.docs.remove(position);
            let state = entry.state;
            let mut entry = entry;
            entry.title = info
                .title
                .clone()
                .unwrap_or_else(|| file_stem(path));
            entry.author = info.author.clone();
            entry.format = info.format;
            entry.last_opened_ms = now;
            let title = entry.title.clone();
            db.docs.insert(0, entry);
            (state, title)
        });
        let _ = title;
        state.map(|state| ReadingState {
            locator: kitab_core::Locator::Fixed {
                page: state.page,
                x: state.x,
                y: state.y,
            },
            zoom: state.zoom,
            rotation: state.rotation,
            progress: self
                .db
                .lock()
                .ok()
                .and_then(|db| db.docs.first().map(|doc| doc.progress))
                .unwrap_or(0.0),
        })
    }

    fn save_state(&self, path: &Path, state: ReadingState) {
        let path = &canonical(path);
        let (page, x, y) = match state.locator {
            kitab_core::Locator::Fixed { page, x, y } => (page, x, y),
            _ => (0, 0.0, 0.0),
        };
        let saved = State {
            page,
            x,
            y,
            zoom: state.zoom,
            rotation: state.rotation,
        };
        self.with_db(|db| {
            if let Some(entry) = db.docs.iter_mut().find(|doc| doc.path == *path) {
                entry.state = Some(saved);
                entry.progress = state.progress;
                let last = entry.last_opened_ms;
                entry.last_opened_ms = last.max(now_ms());
            } else {
                db.docs.insert(
                    0,
                    Entry {
                        path: path.clone(),
                        title: file_stem(path),
                        format: Format::from_extension(
                            path.extension().and_then(|ext| ext.to_str()).unwrap_or(""),
                        )
                        .unwrap_or(Format::Pdf),
                        progress: state.progress,
                        last_opened_ms: now_ms(),
                        state: Some(saved),
                        ..Entry::default()
                    },
                );
            }
        });
    }

    fn recent(&self, limit: usize) -> Vec<RecentItem> {
        let db = self.db.lock().unwrap_or_else(|poison| poison.into_inner());
        db.docs
            .iter()
            .take(limit)
            .map(|doc| RecentItem {
                path: doc.path.clone(),
                title: if doc.title.is_empty() {
                    file_stem(&doc.path)
                } else {
                    doc.title.clone()
                },
                author: doc.author.clone(),
                format: doc.format,
                progress: doc.progress,
                last_opened_ms: doc.last_opened_ms,
                missing: !doc.path.exists(),
                favourite: false,
            })
            .collect()
    }

    fn save_session(&self, tabs: Vec<SessionTab>) {
        self.with_db(|db| {
            db.session = tabs
                .into_iter()
                .map(|tab| SessionTab {
                    path: canonical(&tab.path),
                    ..tab
                })
                .collect();
        });
    }

    fn end_session(&self) {
        // The session is already written by `save_session`; nothing to mark.
    }

    fn last_session(&self) -> Vec<SessionTab> {
        let db = self.db.lock().unwrap_or_else(|poison| poison.into_inner());
        db.session.clone()
    }

    fn library_size(&self) -> usize {
        self.db
            .lock()
            .map(|db| db.docs.len())
            .unwrap_or_default()
    }

    fn problem(&self) -> Option<String> {
        self.problem.clone()
    }

    fn bookmarks(&self, path: &Path) -> Vec<(i64, u32, String)> {
        let path = &canonical(path);
        let db = self.db.lock().unwrap_or_else(|poison| poison.into_inner());
        db.bookmarks
            .get(path)
            .map(|marks| {
                marks
                    .iter()
                    .map(|mark| (mark.id, mark.page, mark.title.clone()))
                    .collect()
            })
            .unwrap_or_default()
    }

    fn add_bookmark(&self, path: &Path, page: u32, title: &str) -> Option<i64> {
        let path = &canonical(path);
        self.with_db(|db| {
            let id = db.next_id;
            db.next_id += 1;
            db.bookmarks
                .entry(path.clone())
                .or_default()
                .push(Bookmark {
                    id,
                    page,
                    title: title.to_string(),
                });
            id
        })
        .into()
    }

    fn remove_bookmark(&self, id: i64) {
        self.with_db(|db| {
            for marks in db.bookmarks.values_mut() {
                marks.retain(|mark| mark.id != id);
            }
        });
    }

    fn clear_history(&self) -> bool {
        self.with_db(|db| {
            db.docs.clear();
            db.session.clear();
        });
        true
    }

    fn size_bytes(&self) -> Option<u64> {
        std::fs::metadata(&self.path).ok().map(|meta| meta.len())
    }
}

/// A path as stored: absolute, so a later launch from another directory still finds it.
fn canonical(path: &Path) -> PathBuf {
    let Ok(resolved) = path.canonicalize() else {
        return path.to_path_buf();
    };
    // Windows returns the extended-length form (`\\?\C:\...`). It works, but it is ugly in
    // library.json and confuses anything that prints or re-parses the path.
    let text = resolved.to_string_lossy();
    if let Some(rest) = text.strip_prefix(r"\\?\UNC\") {
        PathBuf::from(format!(r"\\{rest}"))
    } else if let Some(rest) = text.strip_prefix(r"\\?\") {
        PathBuf::from(rest)
    } else {
        resolved
    }
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |done| done.as_millis() as i64)
}

fn file_stem(path: &Path) -> String {
    path.file_stem()
        .map(|stem| stem.to_string_lossy().into_owned())
        .unwrap_or_else(|| "Untitled".to_string())
}

// ── library.json ────────────────────────────────────────────────────────

fn zoom_name(zoom: ZoomMode) -> String {
    match zoom {
        ZoomMode::FitPage => "fit-page".into(),
        ZoomMode::FitWidth => "fit-width".into(),
        ZoomMode::ActualSize => "actual".into(),
        ZoomMode::Custom(factor) => format!("custom:{factor}"),
    }
}

fn zoom_from_name(name: &str) -> ZoomMode {
    match name {
        "fit-page" => ZoomMode::FitPage,
        "actual" => ZoomMode::ActualSize,
        "custom:" => ZoomMode::FitWidth,
        other => match other.strip_prefix("custom:") {
            Some(factor) => factor.parse().map_or(ZoomMode::FitWidth, ZoomMode::Custom),
            None => ZoomMode::FitWidth,
        },
    }
}

fn format_name(format: Format) -> &'static str {
    match format {
        Format::Pdf => "pdf",
        Format::Xps => "xps",
        Format::Epub => "epub",
        Format::Mobi => "mobi",
        Format::Fb2 => "fb2",
        Format::Cbz => "cbz",
        Format::Cbr => "cbr",
        Format::Cb7 => "cb7",
        Format::Djvu => "djvu",
        Format::Image => "image",
        Format::Txt => "txt",
        Format::Markdown => "markdown",
        Format::AsciiDoc => "asciidoc",
        Format::Code => "code",
    }
}

fn format_from_name(name: &str) -> Format {
    // These are storage identifiers, not file extensions (notably `image` and `code`).
    // Still accept extension aliases read by older versions of the JSON library.
    let name = name.to_ascii_lowercase();
    match name.as_str() {
        "pdf" => Format::Pdf,
        "xps" => Format::Xps,
        "epub" => Format::Epub,
        "mobi" => Format::Mobi,
        "fb2" => Format::Fb2,
        "cbz" => Format::Cbz,
        "cbr" => Format::Cbr,
        "cb7" => Format::Cb7,
        "djvu" => Format::Djvu,
        "image" => Format::Image,
        "txt" => Format::Txt,
        "markdown" => Format::Markdown,
        "asciidoc" => Format::AsciiDoc,
        "code" => Format::Code,
        other => Format::from_extension(other).unwrap_or(Format::Pdf),
    }
}

fn to_json(db: &Db) -> Value {
    let docs: Vec<Value> = db
        .docs
        .iter()
        .map(|entry| {
            let state = entry.state.map(|state| {
                json!({
                    "page": state.page,
                    "x": state.x,
                    "y": state.y,
                    "zoom": zoom_name(state.zoom),
                    "rotation": state.rotation,
                })
            });
            json!({
                "path": entry.path.to_string_lossy(),
                "title": entry.title,
                "author": entry.author,
                "format": format_name(entry.format),
                "progress": entry.progress,
                "last": entry.last_opened_ms,
                "state": state,
            })
        })
        .collect();
    let session: Vec<Value> = db
        .session
        .iter()
        .map(|tab| {
            json!({
                "path": tab.path.to_string_lossy(),
                "active": tab.active,
                "pinned": tab.pinned,
            })
        })
        .collect();
    let bookmarks: Vec<Value> = db
        .bookmarks
        .iter()
        .map(|(path, marks)| {
            json!({
                "path": path.to_string_lossy(),
                "marks": marks.iter().map(|mark| json!({
                    "id": mark.id, "page": mark.page, "title": mark.title,
                })).collect::<Vec<_>>(),
            })
        })
        .collect();
    json!({
        "version": 1,
        "documents": docs,
        "session": session,
        "bookmarks": bookmarks,
    })
}

fn from_json(text: &str) -> Result<Db, String> {
    let value: Value = serde_json::from_str(text).map_err(|error| error.to_string())?;
    let mut db = Db {
        next_id: 1,
        ..Db::default()
    };
    if let Some(docs) = value.get("documents").and_then(Value::as_array) {
        for doc in docs {
            let Some(path) = doc.get("path").and_then(Value::as_str) else {
                continue;
            };
            let state = doc.get("state").and_then(|state| {
                Some(State {
                    page: state.get("page")?.as_u64()? as u32,
                    x: state.get("x")?.as_f64()? as f32,
                    y: state.get("y")?.as_f64()? as f32,
                    zoom: zoom_from_name(state.get("zoom")?.as_str()?),
                    rotation: state.get("rotation")?.as_u64()? as u16,
                })
            });
            db.docs.push(Entry {
                path: PathBuf::from(path),
                title: doc
                    .get("title")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
                author: doc
                    .get("author")
                    .and_then(Value::as_str)
                    .map(str::to_string),
                format: format_from_name(
                    doc.get("format").and_then(Value::as_str).unwrap_or("pdf"),
                ),
                progress: doc.get("progress").and_then(Value::as_f64).unwrap_or(0.0) as f32,
                last_opened_ms: doc.get("last").and_then(Value::as_i64).unwrap_or(0),
                state,
            });
        }
    }
    if let Some(tabs) = value.get("session").and_then(Value::as_array) {
        for tab in tabs {
            if let Some(path) = tab.get("path").and_then(Value::as_str) {
                db.session.push(SessionTab {
                    path: PathBuf::from(path),
                    active: tab.get("active").and_then(Value::as_bool).unwrap_or(false),
                    pinned: tab.get("pinned").and_then(Value::as_bool).unwrap_or(false),
                });
            }
        }
    }
    if let Some(lists) = value.get("bookmarks").and_then(Value::as_array) {
        for list in lists {
            let Some(path) = list.get("path").and_then(Value::as_str) else {
                continue;
            };
            let marks = list
                .get("marks")
                .and_then(Value::as_array)
                .map(|marks| {
                    marks
                        .iter()
                        .filter_map(|mark| {
                            let id = mark.get("id")?.as_i64()?;
                            db.next_id = db.next_id.max(id + 1);
                            Some(Bookmark {
                                id,
                                page: mark.get("page")?.as_u64()? as u32,
                                title: mark
                                    .get("title")
                                    .and_then(Value::as_str)
                                    .unwrap_or_default()
                                    .to_string(),
                            })
                        })
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            db.bookmarks.insert(PathBuf::from(path), marks);
        }
    }
    Ok(db)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_library() -> PathBuf {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let id = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("kitab-json-tests-{}-{id}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("test directory");
        dir.join("library.json")
    }

    #[test]
    fn old_json_preserves_reading_state_recent_bookmarks_and_unpinned_session() {
        let old = r#"{
            "version": 1,
            "documents": [
                {"path":"book.pdf","title":"旧书","author":"Author","format":"pdf",
                 "progress":0.375,"last":1234567,
                 "state":{"page":12,"x":0.25,"y":0.75,"zoom":"custom:1.5","rotation":90}},
                {"path":"picture.png","title":"Picture","format":"image","last":1234}
            ],
            "session": [{"path":"book.pdf","active":true}, {"path":"picture.png"}],
            "bookmarks": [{"path":"book.pdf","marks":[{"id":7,"page":12,"title":"继续"}]}]
        }"#;
        let db = from_json(old).expect("legacy library");
        assert_eq!(db.docs.len(), 2);
        assert_eq!(db.docs[0].title, "旧书");
        assert_eq!(db.docs[0].author.as_deref(), Some("Author"));
        assert_eq!(db.docs[0].progress, 0.375);
        assert_eq!(db.docs[0].last_opened_ms, 1234567);
        assert_eq!(db.docs[1].format, Format::Image);
        let state = db.docs[0].state.expect("saved state");
        assert_eq!((state.page, state.x, state.y, state.rotation), (12, 0.25, 0.75, 90));
        assert!(matches!(state.zoom, ZoomMode::Custom(factor) if factor == 1.5));
        assert_eq!(db.session.len(), 2);
        assert!(db.session[0].active);
        assert!(!db.session[1].active);
        assert!(db.session.iter().all(|tab| !tab.pinned));
        assert_eq!(db.next_id, 8);
        let marks = &db.bookmarks[Path::new("book.pdf")];
        assert_eq!((marks[0].id, marks[0].page, marks[0].title.as_str()), (7, 12, "继续"));
        let mut expected: Value = serde_json::from_str(old).unwrap();
        expected["session"][0]["pinned"] = json!(false);
        expected["session"][1]["active"] = json!(false);
        expected["session"][1]["pinned"] = json!(false);
        // Serialization normalizes missing optional document fields, not their values.
        expected["documents"][1]["author"] = Value::Null;
        expected["documents"][1]["progress"] = json!(0.0);
        expected["documents"][1]["state"] = Value::Null;
        assert_eq!(to_json(&db), expected);
        let roundtrip = from_json(&to_json(&db).to_string()).unwrap();
        assert_eq!(to_json(&roundtrip), to_json(&db));
    }

    #[test]
    fn session_pins_survive_save_and_reopen_without_touching_other_library_data() {
        let path = temp_library();
        let library = FileLibrary::open(path.clone());
        let doc = path.with_file_name("book.pdf");
        library.save_state(&doc, ReadingState {
            locator: kitab_core::Locator::Fixed { page: 4, x: 0.25, y: 0.75 },
            zoom: ZoomMode::FitPage,
            rotation: 180,
            progress: 0.5,
        });
        assert_eq!(library.add_bookmark(&doc, 4, "Saved bookmark"), Some(1));
        let before = serde_json::from_str::<Value>(&std::fs::read_to_string(&path).unwrap()).unwrap();
        let tabs = vec![
            SessionTab { path: doc, active: false, pinned: true },
            SessionTab { path: path.with_file_name("other.epub"), active: true, pinned: false },
        ];
        library.save_session(tabs.clone());
        drop(library);
        let reopened = FileLibrary::open(path.clone());
        assert!(reopened.problem().is_none());
        assert_eq!(reopened.last_session(), tabs);
        let saved = serde_json::from_str::<Value>(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(saved["version"], 1);
        assert_eq!(saved["documents"], before["documents"]);
        assert_eq!(saved["bookmarks"], before["bookmarks"]);
        let mut unpinned = reopened.last_session();
        unpinned[0].pinned = false;
        reopened.save_session(unpinned.clone());
        assert_eq!(FileLibrary::open(path.clone()).last_session(), unpinned);
        std::fs::remove_dir_all(path.parent().unwrap()).expect("remove test directory");
    }

    #[test]
    fn every_format_roundtrips_through_library_json() {
        let formats = [
            Format::Pdf, Format::Xps, Format::Epub, Format::Mobi, Format::Fb2,
            Format::Cbz, Format::Cbr, Format::Cb7, Format::Djvu, Format::Image,
            Format::Txt, Format::Markdown, Format::AsciiDoc, Format::Code,
        ];
        let db = Db {
            docs: formats.iter().enumerate().map(|(index, &format)| Entry {
                path: PathBuf::from(format!("document-{index}")),
                format,
                ..Entry::default()
            }).collect(),
            ..Db::default()
        };
        let read = from_json(&to_json(&db).to_string()).unwrap();
        for ((expected, entry), source) in formats.iter().zip(read.docs.iter()).zip(db.docs.iter()) {
            assert_eq!(entry.format, *expected, "{}", format_name(source.format));
            assert_eq!(entry.path, source.path);
            assert_eq!(format_from_name(&format_name(*expected).to_ascii_uppercase()), *expected);
        }
    }

    #[test]
    fn legacy_settings_keep_contrast_and_reading_preferences() {
        let settings = Settings::from_json(r#"{
            "version":1,"theme":"nord","density":"standard","ui_scale":125,
            "text_gamma":0.8,"text_gain":1.4,"open_zoom":"actual-size",
            "startup":"last-file","page_colour":"dark"
        }"#).expect("old settings JSON");
        assert_eq!(settings.theme, "nord");
        assert_eq!(settings.ui_scale, 125);
        assert_eq!(settings.text_gamma, 0.8);
        assert_eq!(settings.text_gain, 1.4);
        let saved: Value = serde_json::from_str(&settings.to_json()).unwrap();
        assert_eq!(saved["density"], "standard");
        assert_eq!(saved["open_zoom"], "actual-size");
        assert_eq!(saved["startup"], "last-file");
        assert_eq!(saved["page_colour"], "dark");
        assert_eq!(Settings::from_json(&settings.to_json()), Ok(settings));
    }

    #[test]
    fn legacy_extension_aliases_remain_readable() {
        for (name, format) in [
            ("oxps", Format::Xps), ("azw3", Format::Mobi), ("djv", Format::Djvu),
            ("png", Format::Image), ("jpeg", Format::Image), ("md", Format::Markdown),
            ("mdown", Format::Markdown), ("adoc", Format::AsciiDoc), ("json", Format::Code),
        ] {
            assert_eq!(format_from_name(name), format, "{name}");
        }
        assert_eq!(format_from_name("unknown-future-format"), Format::Pdf);
        let db = from_json(r#"{"documents":[{"path":"legacy.pdf"}]}"#).unwrap();
        assert_eq!(db.docs[0].format, Format::Pdf);
    }
}

// ── start-up ────────────────────────────────────────────────────────────

/// Declare per-monitor DPI awareness before anything creates a window.
///
/// gpui's Windows backend reads the DPI but never calls
/// `SetProcessDpiAwarenessContext`, and the binary carries no manifest. Windows then
/// treats the process as DPI-unaware: it lays the window out in a virtual 96-dpi space
/// and scales the whole surface up for the display. On a 150 % display that means the
/// app's own pixels are stretched 1.5x by the compositor, so every glyph is soft and
/// grey — worst at 100-150 % zoom, where page text is a dozen pixels tall.
#[cfg(windows)]
fn declare_dpi_awareness() {
    use windows::Win32::UI::HiDpi::{
        DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext,
    };
    // Fails harmlessly when the awareness is already set (a host process, or a
    // manifest): the call then returns ERROR_ACCESS_DENIED.
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
}

#[cfg(not(windows))]
fn declare_dpi_awareness() {}

fn main() {
    declare_dpi_awareness();
    // A release build has no console (`windows_subsystem = "windows"`), so a
    // startup problem is otherwise silent. `KITAB_PDF_LOG=<file>` writes the
    // milestones there.
    let log_path = std::env::var_os("KITAB_PDF_LOG");
    write_log(&log_path, "start");

    // No arguments is a normal start: the shell shows its home screen (or the last session)
    // and the user opens a file from there. Extra arguments are ignored beyond the first,
    // because this build opens one document at a time.
    let mut files: Vec<PathBuf> = std::env::args_os().skip(1).map(PathBuf::from).collect();
    files.truncate(1);
    write_log(&log_path, &format!("files: {files:?}"));

    let data_dir = kitab_os::data_dir();
    write_log(&log_path, &format!("data dir: {data_dir:?}"));
    let settings_path = data_dir.as_ref().map(|dir| dir.join("settings.json"));
    let settings = match settings_path
        .as_ref()
        .and_then(|path| std::fs::read_to_string(path).ok())
    {
        Some(text) => Settings::from_json(&text).unwrap_or_else(|error| {
            write_log(&log_path, &format!("settings.json is not valid ({error}), using defaults"));
            Settings::default()
        }),
        None => Settings::default(),
    };
    let library_path = data_dir
        .map(|dir| dir.join("library.json"))
        .unwrap_or_else(|| PathBuf::from("library.json"));
    // The renderers read the text-contrast curve from `kitab_core` (D31); the reader follows
    // the style and updates it again when the setting changes.
    kitab_core::text_contrast::set_text_contrast(settings.text_gamma, settings.text_gain);
    let library = FileLibrary::open(library_path);
    if let Some(problem) = library.problem() {
        write_log(&log_path, &format!("library: {problem}"));
    }

    let app = Application::new().with_assets(kitab_ui::Assets);
    write_log(&log_path, "application created");
    app.run(move |cx: &mut App| {
        write_log(&log_path, "run callback");
        // PDFs go through hayro's scene compiler; pages whose widget appearances it cannot
        // draw (form fields, annotations) are rendered by MuPDF instead (decisions D14).
        let routing = RoutingEngine::new(PdfSceneEngine::new(), MupdfEngine::default_threads());
        // Opening the Direct3D 12 device and vello's pipelines costs ~0.7 s
        // (decisions D20). Start it now, on its own thread, so the first document
        // opened after the shell appears is drawn by the GPU from its first page.
        routing.warm_gpu();
        let engine: Arc<dyn DocEngine> = Arc::new(routing);
        let library: Arc<dyn Library> = Arc::new(library);
        let theme = kitab_theme::builtin(&settings.theme)
            .or_else(|_| kitab_theme::builtin(kitab_theme::BUILTIN_IDS[0]))
            .expect("a built-in theme loads");
        // The shell hands the whole settings file back as JSON whenever a setting changes.
        let save_settings: Arc<dyn Fn(String) + Send + Sync> = {
            let path = settings_path.clone();
            Arc::new(move |text: String| {
                if let Some(path) = &path {
                    if let Some(dir) = path.parent() {
                        let _ = std::fs::create_dir_all(dir);
                    }
                    write_atomically(path, &text);
                }
            })
        };
        let files = files.clone();
        let opened =
            kitab_ui::open_main_window(cx, engine, library, theme, settings, save_settings, files);
        write_log(&log_path, &format!("open_main_window -> {opened}"));
        if !opened {
            eprintln!("could not open the window");
            std::process::exit(1);
        }
    });
}
