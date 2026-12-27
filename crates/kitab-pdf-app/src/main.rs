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
use kitab_core::{DocInfo, Format, ReadingState, RenderRequest, ZoomMode};
use kitab_engine_mupdf::MupdfEngine;
use kitab_engine_pdf::{PdfSceneEngine, RoutingEngine};
use kitab_os::instance::Request;
use kitab_ui::library::{RecentItem, SessionTab};
use kitab_ui::{DocEngine, Library, Settings};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

/// Append one milestone to `KITAB_PDF_LOG`, when it is set.
fn write_log(path: &Option<std::ffi::OsString>, line: &str) {
    let Some(path) = path else {
        return;
    };
    use std::io::Write as _;
    if let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    {
        let _ = writeln!(file, "{line}");
    }
}

/// [`write_log`] for code that has no `log_path` at hand (the library runs off the UI thread).
fn trace(line: &str) {
    write_log(&std::env::var_os("KITAB_PDF_LOG"), line);
}

/// Append a panic to `<data dir>/crash.log`. A release build has no console, so
/// without this an abort leaves nothing behind that a user can send us.
fn install_crash_log(data_dir: Option<PathBuf>) {
    let path = data_dir.map(|dir| dir.join("crash.log"));
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        if let Some(path) = &path {
            use std::io::Write as _;
            if let Some(dir) = path.parent() {
                let _ = std::fs::create_dir_all(dir);
            }
            if let Ok(mut file) = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(path)
            {
                let _ = writeln!(file, "{info}");
            }
        }
        previous(info);
    }));
}

/// Write `text` to `path` through a temporary file, so a crash never leaves half a JSON.
fn write_atomically(path: &Path, text: &str) {
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let tmp = path.with_extension(format!("json.{}.tmp", std::process::id()));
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
    /// When the library first met the document (the Added shelf order).
    added_ms: i64,
    /// The file's mtime when it was last seen (the Modified shelf order).
    modified_ms: i64,
    favourite: bool,
    collections: Vec<i64>,
    /// Explicit completion overrides progress inferred from the reading position.
    finished: Option<bool>,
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
            added_ms: 0,
            modified_ms: 0,
            favourite: false,
            collections: Vec::new(),
            finished: None,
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

#[derive(Clone)]
struct Collection {
    id: i64,
    name: String,
}

#[derive(Default)]
struct Db {
    /// Most recently opened first.
    docs: Vec<Entry>,
    collections: Vec<Collection>,
    session: Vec<SessionTab>,
    bookmarks: HashMap<PathBuf, Vec<Bookmark>>,
    next_id: i64,
}

/// Snapshot tickets already accepted, so detached saves that finish out of
/// order cannot roll the library back to an older position or tab list.
#[derive(Default)]
struct SaveOrders {
    /// The highest accepted ticket per canonical document path.
    states: HashMap<PathBuf, u64>,
    /// The highest accepted ticket for the session's tab list.
    session: u64,
}

/// The library behind `library.json`: documents, recent order, session tabs and bookmarks.
struct FileLibrary {
    path: PathBuf,
    db: Mutex<Db>,
    /// Why the file couldn't be read, shown once by the shell.
    problem: Option<String>,
    /// Renders Home's covers; set once at start-up, before any cover is asked for.
    cover_engine: OnceLock<Arc<MupdfEngine>>,
    /// Guards the snapshot tickets; always locked after `db`.
    orders: Mutex<SaveOrders>,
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
                    Some(format!(
                        "library.json could not be read ({error}); starting empty"
                    )),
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
                Some(format!(
                    "library.json could not be read ({error}); starting empty"
                )),
            ),
        };
        Self {
            path,
            db: Mutex::new(db),
            problem,
            cover_engine: OnceLock::new(),
            orders: Mutex::new(SaveOrders::default()),
        }
    }

    /// Hand the library the engine Home's covers are drawn with.
    fn set_cover_engine(&self, engine: MupdfEngine) {
        let _ = self.cover_engine.set(Arc::new(engine));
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
    fn opened(&self, path: &Path, info: &DocInfo, mark: bool) -> Option<ReadingState> {
        // Stored paths are absolute: the next launch may start in another directory (the
        // shell is often handed `.\book.pdf` relative to wherever the user opened it).
        let path = &canonical(path);
        let now = now_ms();
        let (state, title, progress) = self.with_db(|db| {
            let position = match db.docs.iter().position(|doc| doc.path == *path) {
                Some(index) => index,
                // A new document: keep a state slot, and list it first.
                None => {
                    db.docs.insert(
                        0,
                        Entry {
                            path: path.clone(),
                            added_ms: now,
                            modified_ms: mtime_ms(path).unwrap_or(now),
                            ..Entry::default()
                        },
                    );
                    0
                }
            };
            let entry = db.docs.remove(position);
            let state = entry.state;
            // Return the progress of this book, not whichever book happens to
            // be first when we look again: several restored tabs open at once.
            let progress = entry.progress;
            let mut entry = entry;
            entry.title = info.title.clone().unwrap_or_else(|| file_stem(path));
            entry.author = info.author.clone();
            entry.format = info.format;
            if mark {
                entry.last_opened_ms = now;
            }
            entry.modified_ms = mtime_ms(path).unwrap_or(entry.modified_ms);
            let title = entry.title.clone();
            db.docs.insert(if mark { 0 } else { position }, entry);
            (state, title, progress)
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
            progress,
        })
    }

    fn mark_opened(&self, path: &Path) {
        let path = canonical(path);
        self.with_db(|db| {
            let Some(position) = db.docs.iter().position(|doc| doc.path == path) else {
                return;
            };
            let mut entry = db.docs.remove(position);
            entry.last_opened_ms = now_ms();
            db.docs.insert(0, entry);
        });
    }

    fn save_state(&self, path: &Path, state: ReadingState) {
        // Direct callers did not take a ticket when they made the snapshot.
        // Background readers use `save_state_ordered` instead.
        let order = kitab_ui::library::next_save_order();
        self.save_state_ordered(path, state, order);
    }

    fn save_state_ordered(&self, path: &Path, state: ReadingState, order: u64) {
        let path = canonical(path);
        let (page, x, y) = match state.locator {
            kitab_core::Locator::Fixed { page, x, y } => (page, x, y),
        };
        let saved = State {
            page,
            x,
            y,
            zoom: state.zoom,
            rotation: state.rotation,
        };
        // Both locks in the same order as every other writer: `db`, then
        // `orders`. Checking and applying under them makes the newest ticket
        // win no matter which detached task runs first.
        let mut db = self.db.lock().unwrap_or_else(|poison| poison.into_inner());
        {
            let mut orders = self
                .orders
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            let latest = orders.states.entry(path.clone()).or_insert(0);
            if order <= *latest {
                trace(&format!(
                    "library: ignored older reading state order={order} latest={latest} for {path:?}"
                ));
                return;
            }
            *latest = order;
        }
        if let Some(entry) = db.docs.iter_mut().find(|doc| doc.path == *path) {
            entry.state = Some(saved);
            entry.progress = state.progress;
            // Saving progress does not count as opening a document. Restored
            // tabs must stay out of Recent until the user turns to them.
        } else {
            db.docs.insert(
                0,
                Entry {
                    path: path.clone(),
                    title: file_stem(&path),
                    format: Format::from_extension(
                        path.extension().and_then(|ext| ext.to_str()).unwrap_or(""),
                    )
                    .unwrap_or(Format::Pdf),
                    progress: state.progress,
                    last_opened_ms: now_ms(),
                    added_ms: now_ms(),
                    modified_ms: mtime_ms(&path).unwrap_or_else(now_ms),
                    state: Some(saved),
                    ..Entry::default()
                },
            );
        }
        self.persist(&db);
    }

    fn recent(&self, limit: usize) -> Vec<RecentItem> {
        let db = self.db.lock().unwrap_or_else(|poison| poison.into_inner());
        db.docs
            .iter()
            .filter(|doc| doc.last_opened_ms > 0)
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
                favourite: doc.favourite,
            })
            .collect()
    }

    fn shelf(&self, kind: kitab_ui::ShelfKind, sort: kitab_ui::ShelfSort) -> Vec<RecentItem> {
        if kind == kitab_ui::ShelfKind::Recent {
            return self.recent(usize::MAX);
        }
        let db = self.db.lock().unwrap_or_else(|poison| poison.into_inner());
        shelf_items(&db, kind, sort)
    }

    fn doc_flags(&self, path: &Path) -> Option<(bool, Vec<i64>)> {
        let path = canonical(path);
        let db = self.db.lock().unwrap_or_else(|poison| poison.into_inner());
        let doc = db.docs.iter().find(|doc| doc.path == path)?;
        Some((doc.favourite, doc.collections.clone()))
    }

    fn set_favourite(&self, path: &Path, favourite: bool) {
        let path = canonical(path);
        self.with_db(|db| {
            if let Some(doc) = db.docs.iter_mut().find(|doc| doc.path == path) {
                doc.favourite = favourite;
            }
        });
    }

    fn set_finished(&self, path: &Path, finished: bool) {
        let path = canonical(path);
        self.with_db(|db| {
            if let Some(doc) = db.docs.iter_mut().find(|doc| doc.path == path) {
                doc.finished = Some(finished);
            }
        });
    }

    fn collections(&self) -> Vec<kitab_ui::library::CollectionInfo> {
        let db = self.db.lock().unwrap_or_else(|poison| poison.into_inner());
        let mut result = db
            .collections
            .iter()
            .map(|collection| kitab_ui::library::CollectionInfo {
                id: collection.id,
                name: collection.name.clone(),
                count: db
                    .docs
                    .iter()
                    .filter(|doc| doc.collections.contains(&collection.id))
                    .count() as u32,
                synced: false,
            })
            .collect::<Vec<_>>();
        result.sort_by_cached_key(|collection| collection.name.to_lowercase());
        result
    }

    fn create_collection(&self, name: &str) -> Option<i64> {
        let name = name.trim();
        if name.is_empty() {
            return None;
        }
        self.with_db(|db| {
            if let Some(collection) = db
                .collections
                .iter()
                .find(|collection| collection.name == name)
            {
                return Some(collection.id);
            }
            let id = db.next_id.max(1);
            db.next_id = id.checked_add(1)?;
            db.collections.push(Collection {
                id,
                name: name.into(),
            });
            Some(id)
        })
    }

    fn rename_collection(&self, id: i64, name: &str) {
        let name = name.trim();
        if name.is_empty() {
            return;
        }
        self.with_db(|db| {
            if db
                .collections
                .iter()
                .any(|collection| collection.id != id && collection.name == name)
            {
                return;
            }
            if let Some(collection) = db
                .collections
                .iter_mut()
                .find(|collection| collection.id == id)
            {
                collection.name = name.into();
            }
        });
    }

    fn delete_collection(&self, id: i64) {
        self.with_db(|db| {
            db.collections.retain(|collection| collection.id != id);
            for doc in &mut db.docs {
                doc.collections.retain(|member| *member != id);
            }
        });
    }

    fn set_in_collection(&self, id: i64, path: &Path, inside: bool) {
        let path = canonical(path);
        self.with_db(|db| {
            if !db.collections.iter().any(|collection| collection.id == id) {
                return;
            }
            if let Some(doc) = db.docs.iter_mut().find(|doc| doc.path == path) {
                if inside && !doc.collections.contains(&id) {
                    doc.collections.push(id);
                } else if !inside {
                    doc.collections.retain(|member| *member != id);
                }
            }
        });
    }

    fn forget(&self, path: &Path) -> bool {
        let path = canonical(path);
        self.with_db(|db| {
            let before = db.docs.len();
            db.docs.retain(|doc| doc.path != path);
            db.session.retain(|tab| tab.path != path);
            db.bookmarks.remove(&path);
            before != db.docs.len()
        })
    }

    fn relocate(&self, from: &Path, to: &Path) -> bool {
        let from = canonical(from);
        let to = canonical(to);
        self.with_db(|db| {
            if from != to && db.docs.iter().any(|doc| doc.path == to) {
                return false;
            }
            let Some(doc) = db.docs.iter_mut().find(|doc| doc.path == from) else {
                return false;
            };
            doc.path = to.clone();
            doc.modified_ms = mtime_ms(&to).unwrap_or(doc.modified_ms);
            if from != to {
                if let Some(marks) = db.bookmarks.remove(&from) {
                    db.bookmarks.entry(to.clone()).or_default().extend(marks);
                }
                for tab in &mut db.session {
                    if tab.path == from {
                        tab.path = to.clone();
                    }
                }
            }
            true
        })
    }

    fn save_session(&self, tabs: Vec<SessionTab>) {
        let order = kitab_ui::library::next_save_order();
        self.save_session_ordered(tabs, order);
    }

    fn save_session_ordered(&self, tabs: Vec<SessionTab>, order: u64) {
        let mut db = self.db.lock().unwrap_or_else(|poison| poison.into_inner());
        {
            let mut orders = self
                .orders
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            if order <= orders.session {
                trace(&format!(
                    "library: ignored older session order={order} latest={}",
                    orders.session
                ));
                return;
            }
            orders.session = order;
        }
        db.session = tabs
            .into_iter()
            .map(|tab| SessionTab {
                path: canonical(&tab.path),
                ..tab
            })
            .collect();
        self.persist(&db);
    }

    fn save_on_quit(&self, states: Vec<(PathBuf, ReadingState)>, tabs: Option<Vec<SessionTab>>) {
        // These snapshots are taken last, so they get tickets after every
        // debounced save already in flight; those older tasks are ignored if
        // they happen to finish after this synchronous final write.
        for (path, state) in states {
            let order = kitab_ui::library::next_save_order();
            self.save_state_ordered(&path, state, order);
        }
        if let Some(tabs) = tabs {
            let order = kitab_ui::library::next_save_order();
            self.save_session_ordered(tabs, order);
        }
    }

    fn end_session(&self) {
        // The session is already written by `save_session`; nothing to mark.
    }

    fn last_session(&self) -> Vec<SessionTab> {
        let db = self.db.lock().unwrap_or_else(|poison| poison.into_inner());
        db.session.clone()
    }

    fn library_size(&self) -> usize {
        self.db.lock().map(|db| db.docs.len()).unwrap_or_default()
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
            for doc in &mut db.docs {
                doc.state = None;
                doc.progress = 0.0;
                doc.last_opened_ms = 0;
            }
        });
        true
    }

    fn cover(&self, path: &Path, size: u32) -> Option<Vec<u8>> {
        // One PNG per file version, cached under data_dir/covers, like the original
        // reader's (`kitab/src/adapters.rs` `cover`).
        use std::hash::{Hash, Hasher};
        let meta = std::fs::metadata(path).ok()?;
        let modified = meta
            .modified()
            .ok()
            .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
            .map_or(0, |done| done.as_secs());
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        (path, modified, meta.len(), size).hash(&mut hasher);
        let file = kitab_os::data_dir()?
            .join("covers")
            .join(format!("{:016x}.png", hasher.finish()));
        if let Ok(png) = std::fs::read(&file) {
            return Some(png);
        }
        // A locked document shows its generated cover: never prompt here.
        let engine = self.cover_engine.get()?.clone();
        let (handle, info) = engine.open(path, None).ok()?;
        let png = (|| -> Option<Vec<u8>> {
            let page = info.page_sizes.first()?;
            let scale = size as f32 / page.w.max(page.h);
            let bitmap = engine
                .render_page(
                    handle,
                    RenderRequest {
                        page: 0,
                        scale,
                        rotation: 0,
                        tile: None,
                        generation: 0,
                    },
                )
                .ok()??;
            let mut rgba = bitmap.bgra;
            for pixel in rgba.chunks_exact_mut(4) {
                pixel.swap(0, 2); // BGRA -> RGBA for the PNG encoder
            }
            let image = image::RgbaImage::from_raw(bitmap.width, bitmap.height, rgba)?;
            let mut png = Vec::new();
            image
                .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
                .ok()?;
            Some(png)
        })();
        engine.close(handle);
        let png = png?;
        if let Some(dir) = file.parent()
            && std::fs::create_dir_all(dir).is_ok()
        {
            let tmp = file.with_extension(format!("{}.tmp", std::process::id()));
            if std::fs::write(&tmp, &png).is_ok() {
                let _ = std::fs::rename(&tmp, &file);
            }
        }
        Some(png)
    }

    fn size_bytes(&self) -> Option<u64> {
        std::fs::metadata(&self.path).ok().map(|meta| meta.len())
    }
}

/// The documents on a shelf (not Recent), ordered as the UI asks. `missing` is
/// left to the shell's background check, so no file is touched here.
fn shelf_items(db: &Db, kind: kitab_ui::ShelfKind, sort: kitab_ui::ShelfSort) -> Vec<RecentItem> {
    use kitab_ui::{ShelfKind, ShelfSort};
    let mut items: Vec<RecentItem> = db
        .docs
        .iter()
        .filter(|doc| match kind {
            ShelfKind::All => true,
            ShelfKind::Recent => doc.last_opened_ms > 0,
            ShelfKind::InProgress => {
                doc.progress > 0.0 && !doc.finished.unwrap_or(doc.progress >= 1.0)
            }
            ShelfKind::Finished => doc.finished.unwrap_or(doc.progress >= 1.0),
            ShelfKind::Favourites => doc.favourite,
            ShelfKind::Collection(id) => doc.collections.contains(&id),
        })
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
            missing: false,
            favourite: doc.favourite,
        })
        .collect();
    let added = |path: &Path| {
        db.docs
            .iter()
            .find(|doc| doc.path == *path)
            .map_or(0, |doc| doc.added_ms)
    };
    let modified = |path: &Path| {
        db.docs
            .iter()
            .find(|doc| doc.path == *path)
            .map_or(0, |doc| doc.modified_ms)
    };
    match sort {
        ShelfSort::Opened => items.sort_by(|a, b| b.last_opened_ms.cmp(&a.last_opened_ms)),
        ShelfSort::Title => {
            items.sort_by(|a, b| a.title.to_lowercase().cmp(&b.title.to_lowercase()))
        }
        ShelfSort::FileName => items.sort_by(|a, b| {
            let name = |item: &RecentItem| {
                item.path
                    .file_name()
                    .map(|name| name.to_string_lossy().to_lowercase())
                    .unwrap_or_default()
            };
            name(a).cmp(&name(b))
        }),
        ShelfSort::Added => items.sort_by(|a, b| added(&b.path).cmp(&added(&a.path))),
        ShelfSort::Modified => items.sort_by(|a, b| modified(&b.path).cmp(&modified(&a.path))),
    }
    items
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

/// A file's modification time in Unix milliseconds, if it can be told.
fn mtime_ms(path: &Path) -> Option<i64> {
    std::fs::metadata(path)
        .ok()?
        .modified()
        .ok()?
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .map(|done| done.as_millis() as i64)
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
                "added": entry.added_ms,
                "modified": entry.modified_ms,
                "favourite": entry.favourite,
                "collections": entry.collections,
                "finished": entry.finished,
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
        "collections": db.collections.iter().map(|collection| json!({
            "id": collection.id, "name": collection.name,
        })).collect::<Vec<_>>(),
        "next_id": db.next_id,
    })
}

fn from_json(text: &str) -> Result<Db, String> {
    let value: Value = serde_json::from_str(text).map_err(|error| error.to_string())?;
    let mut db = Db {
        next_id: value
            .get("next_id")
            .and_then(Value::as_i64)
            .unwrap_or(1)
            .max(1),
        ..Db::default()
    };
    if let Some(collections) = value.get("collections").and_then(Value::as_array) {
        for collection in collections {
            let Some(id) = collection
                .get("id")
                .and_then(Value::as_i64)
                .filter(|id| *id > 0 && *id < i64::MAX)
            else {
                continue;
            };
            let Some(name) = collection
                .get("name")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|name| !name.is_empty())
            else {
                continue;
            };
            if db
                .collections
                .iter()
                .any(|collection| collection.id == id || collection.name == name)
            {
                continue;
            }
            db.next_id = db.next_id.max(id + 1);
            db.collections.push(Collection {
                id,
                name: name.into(),
            });
        }
    }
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
            let last_opened_ms = doc.get("last").and_then(Value::as_i64).unwrap_or(0);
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
                last_opened_ms,
                // Older library.json files have no "added"/"modified": the last
                // opened time is the best fallback for Added; Modified stays 0.
                added_ms: doc
                    .get("added")
                    .and_then(Value::as_i64)
                    .unwrap_or(last_opened_ms),
                modified_ms: doc.get("modified").and_then(Value::as_i64).unwrap_or(0),
                favourite: doc
                    .get("favourite")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                finished: doc.get("finished").and_then(Value::as_bool),
                collections: {
                    let mut ids = doc
                        .get("collections")
                        .and_then(Value::as_array)
                        .into_iter()
                        .flatten()
                        .filter_map(Value::as_i64)
                        .filter(|id| db.collections.iter().any(|collection| collection.id == *id))
                        .collect::<Vec<_>>();
                    ids.sort_unstable();
                    ids.dedup();
                    ids
                },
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
        let dir =
            std::env::temp_dir().join(format!("kitab-json-tests-{}-{id}", std::process::id()));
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
        assert_eq!(
            (state.page, state.x, state.y, state.rotation),
            (12, 0.25, 0.75, 90)
        );
        assert!(matches!(state.zoom, ZoomMode::Custom(factor) if factor == 1.5));
        assert_eq!(db.session.len(), 2);
        assert!(db.session[0].active);
        assert!(!db.session[1].active);
        assert!(db.session.iter().all(|tab| !tab.pinned));
        assert_eq!(db.next_id, 8);
        let marks = &db.bookmarks[Path::new("book.pdf")];
        assert_eq!(
            (marks[0].id, marks[0].page, marks[0].title.as_str()),
            (7, 12, "继续")
        );
        let mut expected: Value = serde_json::from_str(old).unwrap();
        expected["session"][0]["pinned"] = json!(false);
        expected["session"][1]["active"] = json!(false);
        expected["session"][1]["pinned"] = json!(false);
        // Serialization normalizes missing optional document fields, not their values.
        expected["documents"][1]["author"] = Value::Null;
        expected["documents"][1]["progress"] = json!(0.0);
        expected["documents"][1]["state"] = Value::Null;
        // Older files have no "added"/"modified": Added falls back to the last
        // opened time and Modified to 0.
        expected["documents"][0]["added"] = json!(1234567);
        expected["documents"][0]["modified"] = json!(0);
        expected["documents"][1]["added"] = json!(1234);
        expected["documents"][1]["modified"] = json!(0);
        // Organisation was added after this file was written: no favourites,
        // collections or finished flags exist in it.
        for document in expected["documents"].as_array_mut().unwrap() {
            document["favourite"] = json!(false);
            document["collections"] = json!([]);
            document["finished"] = Value::Null;
        }
        expected["collections"] = json!([]);
        expected["next_id"] = json!(8);
        assert_eq!(to_json(&db), expected);
        let roundtrip = from_json(&to_json(&db).to_string()).unwrap();
        assert_eq!(to_json(&roundtrip), to_json(&db));
    }

    #[test]
    fn session_pins_survive_save_and_reopen_without_touching_other_library_data() {
        let path = temp_library();
        let library = FileLibrary::open(path.clone());
        let doc = path.with_file_name("book.pdf");
        library.save_state(
            &doc,
            ReadingState {
                locator: kitab_core::Locator::Fixed {
                    page: 4,
                    x: 0.25,
                    y: 0.75,
                },
                zoom: ZoomMode::FitPage,
                rotation: 180,
                progress: 0.5,
            },
        );
        assert_eq!(library.add_bookmark(&doc, 4, "Saved bookmark"), Some(1));
        let before =
            serde_json::from_str::<Value>(&std::fs::read_to_string(&path).unwrap()).unwrap();
        let tabs = vec![
            SessionTab {
                path: doc,
                active: false,
                pinned: true,
            },
            SessionTab {
                path: path.with_file_name("other.epub"),
                active: true,
                pinned: false,
            },
        ];
        library.save_session(tabs.clone());
        drop(library);
        let reopened = FileLibrary::open(path.clone());
        assert!(reopened.problem().is_none());
        assert_eq!(reopened.last_session(), tabs);
        let saved =
            serde_json::from_str::<Value>(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(saved["version"], 1);
        assert_eq!(saved["documents"], before["documents"]);
        assert_eq!(saved["bookmarks"], before["bookmarks"]);
        let mut unpinned = reopened.last_session();
        unpinned[0].pinned = false;
        reopened.save_session(unpinned.clone());
        assert_eq!(FileLibrary::open(path.clone()).last_session(), unpinned);
        std::fs::remove_dir_all(path.parent().unwrap()).expect("remove test directory");
    }

    /// A save captured before another can run after it in a detached task.
    /// The newest snapshot's ticket must win; a genuinely newer snapshot that
    /// scrolls back must still be accepted.
    #[test]
    fn a_late_older_ticket_cannot_roll_back_state_or_session() {
        let path = temp_library();
        let library = FileLibrary::open(path.clone());
        let doc = path.with_file_name("book.pdf");
        let state = |page, progress| ReadingState {
            locator: kitab_core::Locator::Fixed {
                page,
                x: 0.0,
                y: 0.0,
            },
            zoom: ZoomMode::FitWidth,
            rotation: 0,
            progress,
        };
        let newer = state(40, 0.8);
        let older = state(3, 0.06);
        // Tickets are taken in snapshot order: the older snapshot gets 1, the
        // newer one gets 2, and the detached task for 1 runs last here.
        let older_ticket = kitab_ui::library::next_save_order();
        let newer_ticket = kitab_ui::library::next_save_order();
        let scrolled_back_ticket = kitab_ui::library::next_save_order();
        library.save_state_ordered(&doc, newer, newer_ticket);
        library.save_state_ordered(&doc, older, older_ticket); // late older snapshot
        {
            let db = library.db.lock().unwrap();
            let entry = db
                .docs
                .iter()
                .find(|entry| entry.path == canonical(&doc))
                .unwrap();
            assert_eq!(entry.state.unwrap().page, 40);
            assert_eq!(entry.progress, 0.8);
        }
        // The user really scrolled back: this is a new snapshot, so it wins.
        library.save_state_ordered(&doc, older, scrolled_back_ticket);
        {
            let db = library.db.lock().unwrap();
            let entry = db
                .docs
                .iter()
                .find(|entry| entry.path == canonical(&doc))
                .unwrap();
            assert_eq!(entry.state.unwrap().page, 3);
            assert_eq!(entry.progress, 0.06);
        }

        let other = path.with_file_name("other.epub");
        let tabs_new = vec![
            SessionTab {
                path: doc.clone(),
                active: true,
                pinned: false,
            },
            SessionTab {
                path: other.clone(),
                active: false,
                pinned: false,
            },
        ];
        let tabs_old = vec![SessionTab {
            path: doc.clone(),
            active: false,
            pinned: false,
        }];
        let old_tabs_ticket = kitab_ui::library::next_save_order();
        let new_tabs_ticket = kitab_ui::library::next_save_order();
        let changed_tabs_ticket = kitab_ui::library::next_save_order();
        library.save_session_ordered(tabs_new.clone(), new_tabs_ticket);
        library.save_session_ordered(tabs_old.clone(), old_tabs_ticket); // late older snapshot
        assert_eq!(library.last_session(), tabs_new);
        // A genuine tab change gets a newer ticket and is accepted.
        library.save_session_ordered(tabs_old.clone(), changed_tabs_ticket);
        assert_eq!(library.last_session(), tabs_old);

        // Quitting saves synchronously after taking the newest tickets; a
        // debounced task that captured an older position and runs afterwards
        // (before process exit) must not overwrite the final state.
        let stale_state_ticket = kitab_ui::library::next_save_order();
        let stale_session_ticket = kitab_ui::library::next_save_order();
        let final_state = state(77, 0.95);
        let closed_doc = path.with_file_name("closed-before-quit.pdf");
        let closed_state = state(31, 0.39);
        let final_tabs = tabs_new.clone();
        library.save_on_quit(
            vec![
                (closed_doc.clone(), closed_state),
                (doc.clone(), final_state),
            ],
            Some(final_tabs.clone()),
        );
        library.save_state_ordered(&doc, older, stale_state_ticket);
        library.save_session_ordered(tabs_old, stale_session_ticket);
        let reopened = FileLibrary::open(path.clone());
        assert_eq!(reopened.last_session(), final_tabs);
        {
            let db = reopened.db.lock().unwrap();
            let entry = db
                .docs
                .iter()
                .find(|entry| entry.path == canonical(&doc))
                .unwrap();
            assert_eq!(entry.state.unwrap().page, 77);
            assert_eq!(entry.progress, 0.95);
            let entry = db
                .docs
                .iter()
                .find(|entry| entry.path == canonical(&closed_doc))
                .unwrap();
            assert_eq!(entry.state.unwrap().page, 31);
            assert_eq!(entry.progress, 0.39);
        }
        std::fs::remove_dir_all(path.parent().unwrap()).expect("remove test directory");
    }

    #[test]
    fn every_format_roundtrips_through_library_json() {
        let formats = [
            Format::Pdf,
            Format::Xps,
            Format::Epub,
            Format::Mobi,
            Format::Fb2,
            Format::Cbz,
            Format::Cbr,
            Format::Cb7,
            Format::Djvu,
            Format::Image,
            Format::Txt,
            Format::Markdown,
            Format::AsciiDoc,
            Format::Code,
        ];
        let db = Db {
            docs: formats
                .iter()
                .enumerate()
                .map(|(index, &format)| Entry {
                    path: PathBuf::from(format!("document-{index}")),
                    format,
                    ..Entry::default()
                })
                .collect(),
            ..Db::default()
        };
        let read = from_json(&to_json(&db).to_string()).unwrap();
        for ((expected, entry), source) in formats.iter().zip(read.docs.iter()).zip(db.docs.iter())
        {
            assert_eq!(entry.format, *expected, "{}", format_name(source.format));
            assert_eq!(entry.path, source.path);
            assert_eq!(
                format_from_name(&format_name(*expected).to_ascii_uppercase()),
                *expected
            );
        }
    }

    #[test]
    fn legacy_settings_keep_contrast_and_reading_preferences() {
        let settings = Settings::from_json(
            r#"{
            "version":1,"theme":"nord","density":"standard","ui_scale":125,
            "text_gamma":0.8,"text_gain":1.4,"open_zoom":"actual-size",
            "startup":"last-file","page_colour":"dark"
        }"#,
        )
        .expect("old settings JSON");
        assert_eq!(settings.theme, "nord");
        assert_eq!(settings.ui_scale, 125);
        assert_eq!(settings.text_gamma, 0.8);
        assert_eq!(settings.text_gain, 1.4);
        let saved: Value = serde_json::from_str(&settings.to_json()).unwrap();
        assert_eq!(saved["density"], "standard");
        assert_eq!(saved["open_zoom"], "actual-size");
        assert_eq!(saved["startup"], "last-file");
        assert_eq!(saved["single_instance"], true);
        assert_eq!(saved["page_colour"], "dark");
        assert_eq!(Settings::from_json(&settings.to_json()), Ok(settings));
    }

    #[test]
    fn single_instance_defaults_on_and_survives_style_changes() {
        assert!(Settings::default().single_instance);
        let settings = Settings::from_json(r#"{"single_instance":false}"#).unwrap();
        let theme = kitab_theme::builtin(&settings.theme).unwrap();
        let style = kitab_ui::Style::from_settings(theme, &settings);
        assert!(
            !Settings::from_json(&style.settings().to_json())
                .unwrap()
                .single_instance
        );
    }

    #[test]
    fn launch_keeps_all_files_and_print_verb() {
        let args = ["--print-ui", "a.pdf", "中文 b.pdf", "--ignored", "c.pdf"];
        let request = launch_request(args.into_iter().map(Into::into));
        assert!(request.print);
        assert_eq!(request.paths.len(), 3);
        for (path, name) in request.paths.iter().zip(["a.pdf", "中文 b.pdf", "c.pdf"]) {
            assert!(path.is_absolute() && path.ends_with(name));
        }
        assert_eq!(launch_request([]), Request::default());
    }

    #[cfg(windows)]
    #[test]
    fn file_open_forwards_only_with_single_instance_off() {
        let open = Request::open(vec!["a.pdf".into()]);
        assert!(!forward_file_open(&open, true));
        assert!(forward_file_open(&open, false));
        assert!(!forward_file_open(&Request::default(), false));
        assert!(forward_file_open(&Request::default(), true));
        let tool = kitab_os::instance::Request {
            tool: Some(kitab_os::instance::Tool::Merge),
            paths: vec!["a.pdf".into()],
            print: false,
        };
        assert!(forward_file_open(&tool, true));
        assert!(!forward_file_open(&tool, false));
    }

    #[cfg(windows)]
    #[test]
    #[ignore = "requires local Windows named pipes outside the build sandbox"]
    fn single_instance_handoff_and_isolation() {
        use kitab_os::instance::{Claim, claim_pdf};
        let dir = std::env::temp_dir().join(format!("kitab-claim-test-{}", std::process::id()));
        let request = launch_request(["a.pdf".into(), "中文 b.pdf".into(), "--print-ui".into()]);
        let Claim::Primary(listener) = claim_pdf(&request, &dir, true) else {
            panic!("another reader owns the test endpoint");
        };
        let (tx, rx) = std::sync::mpsc::channel();
        listener.run_checked(move |req| {
            let accept = req.print;
            tx.send(req).is_ok() && accept
        });
        assert!(matches!(
            claim_pdf(&request, &dir, false),
            Claim::Primary(_)
        ));
        assert!(matches!(
            claim_pdf(&request, &dir.join("other"), true),
            Claim::Primary(_)
        ));
        assert!(rx.try_recv().is_err());
        for _ in 0..3 {
            assert!(matches!(claim_pdf(&request, &dir, true), Claim::Forwarded));
            assert_eq!(rx.try_recv().unwrap(), request);
        }
        // A rejected delivery must leave the caller in charge of opening its files.
        let rejected = Request::open(request.paths.clone());
        assert!(matches!(
            claim_pdf(&rejected, &dir, true),
            Claim::Primary(_)
        ));
        assert_eq!(rx.try_recv().unwrap(), rejected);
        let large = Request::open(vec![dir.join("文".repeat(23_000))]);
        assert!(matches!(claim_pdf(&large, &dir, true), Claim::Primary(_)));
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn legacy_extension_aliases_remain_readable() {
        for (name, format) in [
            ("oxps", Format::Xps),
            ("azw3", Format::Mobi),
            ("djv", Format::Djvu),
            ("png", Format::Image),
            ("jpeg", Format::Image),
            ("md", Format::Markdown),
            ("mdown", Format::Markdown),
            ("adoc", Format::AsciiDoc),
            ("json", Format::Code),
        ] {
            assert_eq!(format_from_name(name), format, "{name}");
        }
        assert_eq!(format_from_name("unknown-future-format"), Format::Pdf);
        let db = from_json(r#"{"documents":[{"path":"legacy.pdf"}]}"#).unwrap();
        assert_eq!(db.docs[0].format, Format::Pdf);
    }

    #[test]
    fn shelf_orders_and_filters_follow_the_ui() {
        use kitab_ui::{ShelfKind, ShelfSort};
        let mut db = Db::default();
        db.docs = vec![
            Entry {
                path: PathBuf::from("zebra.pdf"),
                title: "Zebra".into(),
                progress: 0.0,
                last_opened_ms: 300,
                added_ms: 100,
                modified_ms: 50,
                ..Entry::default()
            },
            Entry {
                path: PathBuf::from("alpha.pdf"),
                title: "Alpha".into(),
                progress: 0.5,
                last_opened_ms: 100,
                added_ms: 300,
                modified_ms: 30,
                ..Entry::default()
            },
            Entry {
                path: PathBuf::from("beta.pdf"),
                title: "beta".into(),
                progress: 1.0,
                last_opened_ms: 200,
                added_ms: 200,
                modified_ms: 10,
                ..Entry::default()
            },
        ];
        let names = |items: &[RecentItem]| -> Vec<String> {
            items
                .iter()
                .map(|item| {
                    item.path
                        .file_name()
                        .unwrap()
                        .to_string_lossy()
                        .into_owned()
                })
                .collect()
        };
        let all = ShelfKind::All;
        assert_eq!(
            names(&shelf_items(&db, all, ShelfSort::Opened)),
            ["zebra.pdf", "beta.pdf", "alpha.pdf"]
        );
        assert_eq!(
            names(&shelf_items(&db, all, ShelfSort::Title)),
            ["alpha.pdf", "beta.pdf", "zebra.pdf"]
        );
        assert_eq!(
            names(&shelf_items(&db, all, ShelfSort::FileName)),
            ["alpha.pdf", "beta.pdf", "zebra.pdf"]
        );
        assert_eq!(
            names(&shelf_items(&db, all, ShelfSort::Added)),
            ["alpha.pdf", "beta.pdf", "zebra.pdf"]
        );
        assert_eq!(
            names(&shelf_items(&db, all, ShelfSort::Modified)),
            ["zebra.pdf", "alpha.pdf", "beta.pdf"]
        );
        assert_eq!(
            names(&shelf_items(&db, ShelfKind::InProgress, ShelfSort::Opened)),
            ["alpha.pdf"]
        );
        assert_eq!(
            names(&shelf_items(&db, ShelfKind::Finished, ShelfSort::Opened)),
            ["beta.pdf"]
        );
        assert!(shelf_items(&db, ShelfKind::Favourites, ShelfSort::Opened).is_empty());
        assert!(shelf_items(&db, ShelfKind::Collection(1), ShelfSort::Opened).is_empty());
    }

    #[test]
    fn favourites_and_collection_members_survive_restart_and_deletion() {
        use kitab_ui::{ShelfKind, ShelfSort};
        let path = temp_library();
        let library = FileLibrary::open(path.clone());
        let book = PathBuf::from("collection-book.pdf");
        library.with_db(|db| {
            db.docs.push(Entry {
                path: book.clone(),
                last_opened_ms: 10,
                progress: 0.5,
                ..Entry::default()
            })
        });
        assert!(library.create_collection("  ").is_none());
        let id = library.create_collection("  研究书架  ").unwrap();
        assert_eq!(library.create_collection("研究书架"), Some(id));
        let other = library.create_collection("Other").unwrap();
        library.rename_collection(other, "研究书架");
        assert!(
            library
                .collections()
                .iter()
                .any(|collection| collection.name == "Other")
        );
        library.set_favourite(&book, true);
        library.set_in_collection(id, &book, true);
        library.set_in_collection(id, &book, true);
        library.set_in_collection(999, &book, true);
        assert_eq!(library.doc_flags(&book), Some((true, vec![id])));
        library.rename_collection(id, "书籍");
        library.set_finished(&book, true);
        let reopened = FileLibrary::open(path.clone());
        assert_eq!(reopened.doc_flags(&book), Some((true, vec![id])));
        assert_eq!(
            reopened
                .shelf(ShelfKind::Favourites, ShelfSort::Opened)
                .len(),
            1
        );
        assert!(reopened.recent(1)[0].favourite);
        assert_eq!(
            reopened
                .shelf(ShelfKind::Collection(id), ShelfSort::Title)
                .len(),
            1
        );
        assert_eq!(
            reopened.shelf(ShelfKind::Finished, ShelfSort::Opened).len(),
            1
        );
        assert!(
            reopened
                .shelf(ShelfKind::InProgress, ShelfSort::Opened)
                .is_empty()
        );
        reopened.set_finished(&book, false);
        assert_eq!(
            reopened
                .shelf(ShelfKind::InProgress, ShelfSort::Opened)
                .len(),
            1
        );
        assert_eq!(
            reopened
                .collections()
                .iter()
                .find(|collection| collection.id == id)
                .unwrap()
                .name,
            "书籍"
        );
        assert_eq!(
            reopened
                .collections()
                .iter()
                .find(|collection| collection.id == id)
                .unwrap()
                .count,
            1
        );
        reopened.delete_collection(id);
        let reopened = FileLibrary::open(path.clone());
        assert_eq!(reopened.doc_flags(&book), Some((true, vec![])));
        assert!(reopened.create_collection("New").unwrap() > other);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn clearing_history_keeps_organised_books_bookmarks_and_session() {
        let path = temp_library();
        let library = FileLibrary::open(path.clone());
        let book = PathBuf::from("history-book.pdf");
        library.with_db(|db| {
            db.docs.push(Entry {
                path: book.clone(),
                last_opened_ms: 10,
                progress: 0.5,
                state: Some(State {
                    page: 4,
                    x: 0.0,
                    y: 0.5,
                    zoom: ZoomMode::FitWidth,
                    rotation: 0,
                }),
                ..Entry::default()
            })
        });
        let collection = library.create_collection("Keep").unwrap();
        library.set_favourite(&book, true);
        library.set_in_collection(collection, &book, true);
        library.add_bookmark(&book, 4, "Keep bookmark").unwrap();
        library.save_session(vec![SessionTab {
            path: book.clone(),
            active: true,
            pinned: true,
        }]);
        assert!(library.clear_history());
        let reopened = FileLibrary::open(path.clone());
        assert!(reopened.recent(10).is_empty());
        assert_eq!(reopened.library_size(), 1);
        assert_eq!(reopened.doc_flags(&book), Some((true, vec![collection])));
        assert_eq!(reopened.bookmarks(&book).len(), 1);
        assert_eq!(reopened.last_session().len(), 1);
        assert!(reopened.db.lock().unwrap().docs[0].state.is_none());
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn a_restored_document_stays_out_of_recent_until_activated() {
        let path = temp_library();
        let library = FileLibrary::open(path.clone());
        let book = PathBuf::from("restored-history-book.pdf");
        let info = DocInfo {
            format: Format::Pdf,
            title: Some("Restored book".into()),
            author: None,
            page_count: 1,
            page_sizes: vec![],
            outline: vec![],
            permissions: Default::default(),
            encryption: None,
            repaired: false,
            reflowable: false,
            right_to_left: false,
            page_labels: None,
        };
        assert!(library.opened(&book, &info, true).is_none());
        assert_eq!(library.recent(10).len(), 1);
        assert!(library.clear_history());
        assert!(library.recent(10).is_empty());

        assert!(library.opened(&book, &info, false).is_none());
        assert!(library.recent(10).is_empty());
        library.save_state(
            &book,
            kitab_core::ReadingState {
                locator: kitab_core::Locator::Fixed {
                    page: 3,
                    x: 0.0,
                    y: 12.0,
                },
                zoom: kitab_core::ZoomMode::FitWidth,
                rotation: 0,
                progress: 0.25,
            },
        );
        assert!(
            library.recent(10).is_empty(),
            "a restored tab's progress save must not put it back in Recent"
        );
        library.mark_opened(&book);
        assert_eq!(library.recent(10).len(), 1);
        assert_eq!(library.recent(10)[0].progress, 0.25);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn relocating_and_forgetting_books_preserve_links_without_touching_files() {
        let path = temp_library();
        let library = FileLibrary::open(path.clone());
        let old = PathBuf::from("old-book.pdf");
        let new = PathBuf::from("new-book.pdf");
        let taken = PathBuf::from("taken-book.pdf");
        library.with_db(|db| {
            for book in [&old, &taken] {
                db.docs.push(Entry {
                    path: book.clone(),
                    ..Entry::default()
                });
            }
        });
        let collection = library.create_collection("Moving").unwrap();
        library.set_in_collection(collection, &old, true);
        library.set_favourite(&old, true);
        library.add_bookmark(&old, 2, "Page 3").unwrap();
        library.save_session(vec![SessionTab {
            path: old.clone(),
            active: true,
            pinned: true,
        }]);
        assert!(
            !library.relocate(&old, &taken),
            "do not merge unrelated documents"
        );
        assert!(library.relocate(&old, &new));
        assert_eq!(library.doc_flags(&old), None);
        assert_eq!(library.doc_flags(&new), Some((true, vec![collection])));
        assert_eq!(library.bookmarks(&new).len(), 1);
        assert_eq!(library.last_session()[0].path, new);
        assert!(library.forget(&new));
        let reopened = FileLibrary::open(path.clone());
        assert_eq!(reopened.doc_flags(&new), None);
        assert!(reopened.bookmarks(&new).is_empty());
        assert!(reopened.last_session().is_empty());
        assert_eq!(reopened.collections()[0].count, 0);
        assert_eq!(reopened.library_size(), 1);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn malformed_collection_members_are_filtered_and_legacy_flags_default() {
        let db = from_json(
            r#"{"collections":[{"id":2,"name":"A"},{"id":2,"name":"duplicate"},{"id":3,"name":"A"}],
            "documents":[{"path":"book.pdf","collections":[2,2,99,-1]}]}"#,
        )
        .unwrap();
        assert_eq!(db.collections.len(), 1);
        assert_eq!(db.docs[0].collections, [2]);
        assert!(!db.docs[0].favourite);
        assert_eq!(db.docs[0].finished, None);
        assert_eq!(db.next_id, 3);
    }

    #[test]
    fn covers_render_the_first_page_as_png() {
        let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../../spike/kitab/tests/fixtures/pdf/01-text-outline.pdf");
        if !fixture.is_file() {
            return;
        }
        let library = FileLibrary {
            path: temp_library(),
            db: Mutex::new(Db::default()),
            problem: None,
            cover_engine: OnceLock::new(),
            orders: Mutex::new(SaveOrders::default()),
        };
        library.set_cover_engine(MupdfEngine::new(1));
        let png = library.cover(&fixture, 128).expect("a cover");
        assert!(png.starts_with(b"\x89PNG\r\n\x1a\n"), "PNG signature");
        assert!(
            png.len() > 500,
            "a real first page, not a stub: {} bytes",
            png.len()
        );
        // The cache under data_dir/covers returns the same bytes.
        assert_eq!(library.cover(&fixture, 128).expect("cached cover"), png);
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

fn launch_request(args: impl IntoIterator<Item = std::ffi::OsString>) -> Request {
    let mut request = Request::default();
    for arg in args {
        if arg == "--print-ui" {
            request.print = true;
        } else if !arg.is_empty() && !arg.to_string_lossy().starts_with("--") {
            // Resolve against the launching process's working directory before handoff.
            let path = PathBuf::from(arg);
            request
                .paths
                .push(std::path::absolute(&path).unwrap_or(path));
        }
    }
    request
}

/// With single-instance mode on, a file launch always becomes a fresh reader
/// window showing only the requested files; the launcher must not hand files
/// to a running window. With the mode off, a file open is forwarded to an
/// already running reader and the window adds or activates the files. A
/// launch with no file keeps the ordinary single-instance behavior.
#[cfg(windows)]
fn forward_file_open(request: &Request, single_instance: bool) -> bool {
    if request.tool.is_none() && !request.paths.is_empty() {
        !single_instance
    } else {
        single_instance
    }
}

fn main() {
    declare_dpi_awareness();
    #[cfg(windows)]
    kitab_os::wait_for_predecessor();
    // A release build has no console (`windows_subsystem = "windows"`), so a
    // startup problem is otherwise silent. `KITAB_PDF_LOG=<file>` writes the
    // milestones there.
    let log_path = std::env::var_os("KITAB_PDF_LOG");
    write_log(&log_path, "start");

    // No arguments is a normal start: the shell shows its home screen (or the last session)
    // and the user opens a file from there. `--print-ui file` is Explorer's Print
    // verb: open the file and its print sheet.
    let request = launch_request(std::env::args_os().skip(1));
    write_log(&log_path, &format!("launch: {request:?}"));

    let data_dir = kitab_os::data_dir();
    write_log(&log_path, &format!("data dir: {data_dir:?}"));
    install_crash_log(data_dir.clone());
    let settings_path = data_dir.as_ref().map(|dir| dir.join("settings.json"));
    let settings = match settings_path
        .as_ref()
        .and_then(|path| std::fs::read_to_string(path).ok())
    {
        Some(text) => Settings::from_json(&text).unwrap_or_else(|error| {
            write_log(
                &log_path,
                &format!("settings.json is not valid ({error}), using defaults"),
            );
            Settings::default()
        }),
        None => Settings::default(),
    };
    // A secondary process never reads or writes the library, nor warms up a GPU.
    #[cfg(windows)]
    let listener = match kitab_os::instance::claim_pdf(
        &request,
        data_dir.as_deref().unwrap_or(Path::new(".")),
        forward_file_open(&request, settings.single_instance),
    ) {
        kitab_os::instance::Claim::Forwarded => {
            trace("instance: forwarded");
            return;
        }
        kitab_os::instance::Claim::Primary(listener) => listener,
    };
    let Request {
        paths: files,
        print: print_ui,
        ..
    } = request;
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
        let routing = RoutingEngine::new(
            PdfSceneEngine::for_window(gpui::kitab_adapter_luid()),
            MupdfEngine::default_threads(),
        );
        // Opening the Direct3D 12 device and vello's pipelines costs ~0.7 s
        // (decisions D20). Start it now, on its own thread, so the first document
        // opened after the shell appears is drawn by the GPU from its first page.
        routing.warm_gpu();
        // Home's covers are the documents' first pages, drawn by MuPDF (D35).
        library.set_cover_engine(MupdfEngine::new(2));
        let engine: Arc<dyn DocEngine> = Arc::new(routing);
        let library: Arc<dyn Library> = Arc::new(library);
        let theme = kitab_theme::builtin(&settings.theme)
            .or_else(|_| kitab_theme::builtin(kitab_theme::BUILTIN_IDS[0]))
            .expect("a built-in theme loads");
        // The shell hands the whole settings file back as JSON whenever a setting changes.
        let save_settings: Arc<dyn Fn(String) + Send + Sync> = {
            let path = settings_path.clone();
            let writing = Mutex::new(());
            Arc::new(move |text: String| {
                if let Some(path) = &path {
                    let _guard = writing.lock().unwrap_or_else(|e| e.into_inner());
                    write_atomically(path, &text);
                }
            })
        };
        let opened =
            kitab_ui::open_main_window(cx, engine, library, theme, settings, save_settings, files);
        write_log(&log_path, &format!("open_main_window -> {opened}"));
        if !opened {
            eprintln!("could not open the window");
            std::process::exit(1);
        }
        // Explorer's Print: the file is opening; show its sheet once the
        // reader has the page sizes (or immediately when it is already open).
        if print_ui {
            kitab_ui::print_active(cx);
        }
        #[cfg(windows)]
        {
            let (tx, rx) = async_channel::bounded(1);
            listener.run_checked(move |request| {
                let (done, response) = std::sync::mpsc::sync_channel(1);
                let timeout = std::time::Duration::from_secs(8);
                let deadline = std::time::Instant::now() + timeout;
                tx.try_send((request, done, deadline)).is_ok()
                    && response.recv_timeout(timeout).is_ok()
            });
            cx.spawn(async move |cx| {
                while let Ok((request, done, deadline)) = rx.recv().await {
                    if std::time::Instant::now() >= deadline {
                        continue; // The launcher has fallen back to a local window.
                    }
                    let _ = cx.update(|cx| {
                        trace(&format!("instance: received {request:?}"));
                        if kitab_ui::handle_request(cx, request) {
                            let _ = done.send(());
                        }
                    });
                }
            })
            .detach();
        }
    });
}
