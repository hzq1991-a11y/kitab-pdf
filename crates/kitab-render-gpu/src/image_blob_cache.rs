//! Reuse the bytes of one page image across several scene encodings.
//!
//! A `PageScene` owns its pixels as `Vec<u8>`, and every vello encoding turns
//! them into an `ImageData` blob. Without this cache a zoom step that changes
//! only the scale copies the whole image again (25–103 MiB on the real books),
//! and the new blob identity also makes vello re-upload it to the image atlas.
//!
//! The cache is keyed by the scene allocation, the payload address and its
//! length, and every entry holds a [`Weak`] to the scene: an address reused by
//! a later allocation can never hit, because the old control block is gone.
//! Published scenes are immutable (the engine publishes `Arc<PageScene>` and
//! never edits one), so the reused bytes are the ones the scene still holds.
use kitab_pdf_scene::PageScene;
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex, Weak};
use vello::peniko::Blob;

use crate::scene::ImagePayloads;

/// Enough for one full-resolution scan page (103 MiB) or several mask pages.
const DEFAULT_BUDGET: usize = 128 * 1024 * 1024;

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct Key {
    scene: usize,
    payload: usize,
    len: usize,
}

struct Entry {
    scene: Weak<PageScene>,
    width: u32,
    height: u32,
    blob: Blob<u8>,
}

#[derive(Default)]
struct State {
    entries: HashMap<Key, Entry>,
    order: VecDeque<Key>,
    bytes: usize,
}

/// A bounded, scene-scoped cache of [`Blob`]s for whole page images.
pub struct ImageBlobCache {
    budget: usize,
    reuse_tiles: bool,
    state: Mutex<State>,
}

impl Default for ImageBlobCache {
    fn default() -> Self {
        Self::from_env()
    }
}

impl ImageBlobCache {
    /// `KITAB_PDF_GPU_BLOB_CACHE=0` disables reuse (same-binary A/B);
    /// `KITAB_PDF_GPU_BLOB_CACHE_MIB` bounds the retained payload bytes;
    /// `KITAB_PDF_GPU_TILE_BLOB_REUSE=0` keeps tiles on their small crops.
    pub fn from_env() -> Self {
        let enabled = std::env::var("KITAB_PDF_GPU_BLOB_CACHE").map_or(true, |value| value != "0");
        let budget = std::env::var("KITAB_PDF_GPU_BLOB_CACHE_MIB")
            .ok()
            .and_then(|value| value.parse::<usize>().ok())
            .map_or(DEFAULT_BUDGET, |mib| mib.saturating_mul(1024 * 1024));
        let reuse_tiles =
            std::env::var("KITAB_PDF_GPU_TILE_BLOB_REUSE").map_or(true, |value| value != "0");
        Self {
            budget: if enabled { budget } else { 0 },
            reuse_tiles: reuse_tiles && enabled,
            state: Mutex::new(State::default()),
        }
    }

    /// A payload source for encodings of `scene`.
    pub fn for_scene<'a>(&'a self, scene: &'a Arc<PageScene>) -> ScenePayloads<'a> {
        ScenePayloads { cache: self, scene }
    }

    /// Retained bytes and entries, for probes.
    pub fn stats(&self) -> (usize, usize) {
        let state = self
            .state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        (state.bytes, state.entries.len())
    }

    fn lookup(
        &self,
        key: Key,
        scene: &Arc<PageScene>,
        width: u32,
        height: u32,
    ) -> Option<Blob<u8>> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let entry = state.entries.get(&key)?;
        let alive = entry
            .scene
            .upgrade()
            .is_some_and(|candidate| Arc::ptr_eq(&candidate, scene));
        if !alive || entry.width != width || entry.height != height {
            return None;
        }
        let blob = entry.blob.clone();
        state.touch(key);
        Some(blob)
    }

    fn store(&self, key: Key, scene: &Arc<PageScene>, width: u32, height: u32, blob: Blob<u8>) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let bytes = blob.len();
        if bytes > self.budget {
            return;
        }
        if let Some(previous) = state.entries.remove(&key) {
            state.bytes = state.bytes.saturating_sub(previous.blob.len());
        }
        state.order.push_back(key);
        state.bytes += bytes;
        state.entries.insert(
            key,
            Entry {
                scene: Arc::downgrade(scene),
                width,
                height,
                blob,
            },
        );
        // Dead scenes hold bytes the budget must not keep.
        state
            .entries
            .retain(|_, entry| entry.scene.strong_count() > 0);
        state.prune_order();
        state.bytes = state.entries.values().map(|entry| entry.blob.len()).sum();
        while state.bytes > self.budget {
            let Some(oldest) = state.order.pop_front() else {
                break;
            };
            if let Some(entry) = state.entries.remove(&oldest) {
                state.bytes = state.bytes.saturating_sub(entry.blob.len());
            }
        }
    }
}

impl State {
    fn touch(&mut self, key: Key) {
        if let Some(index) = self.order.iter().position(|candidate| *candidate == key) {
            self.order.remove(index);
        }
        self.order.push_back(key);
    }

    fn prune_order(&mut self) {
        let entries = &self.entries;
        self.order.retain(|key| entries.contains_key(key));
    }
}

/// [`ImagePayloads`] for one scene. Entries die with the scene's `Arc`.
pub struct ScenePayloads<'a> {
    cache: &'a ImageBlobCache,
    scene: &'a Arc<PageScene>,
}

impl ImagePayloads for ScenePayloads<'_> {
    fn cached_blob(&self, width: u32, height: u32, rgba: &[u8]) -> Option<Blob<u8>> {
        if !self.cache.reuse_tiles
            || self.cache.budget == 0
            || rgba.is_empty()
            || width == 0
            || height == 0
        {
            return None;
        }
        let key = Key {
            scene: Arc::as_ptr(self.scene) as usize,
            payload: rgba.as_ptr() as usize,
            len: rgba.len(),
        };
        let blob = self.cache.lookup(key, self.scene, width, height)?;
        #[cfg(feature = "copy-metrics")]
        crate::copy_metrics::reused(blob.len());
        Some(blob)
    }

    fn blob(&self, width: u32, height: u32, rgba: &[u8]) -> Blob<u8> {
        let cacheable = self.cache.budget > 0 && !rgba.is_empty() && width > 0 && height > 0;
        if !cacheable {
            #[cfg(feature = "copy-metrics")]
            let started = crate::copy_metrics::start();
            let blob = Blob::from(rgba.to_vec());
            #[cfg(feature = "copy-metrics")]
            crate::copy_metrics::copied(started, blob.len(), false, true);
            return blob;
        }
        let key = Key {
            scene: Arc::as_ptr(self.scene) as usize,
            payload: rgba.as_ptr() as usize,
            len: rgba.len(),
        };
        if let Some(blob) = self.cache.lookup(key, self.scene, width, height) {
            #[cfg(feature = "copy-metrics")]
            crate::copy_metrics::reused(blob.len());
            return blob;
        }
        #[cfg(feature = "copy-metrics")]
        let started = crate::copy_metrics::start();
        let blob = Blob::from(rgba.to_vec());
        #[cfg(feature = "copy-metrics")]
        crate::copy_metrics::copied(started, blob.len(), false, true);
        self.cache
            .store(key, self.scene, width, height, blob.clone());
        blob
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kitab_pdf_scene::{Item, PageScene};

    fn page(width: u32, height: u32) -> Arc<PageScene> {
        let rgba = vec![7u8; (width * height * 4) as usize];
        Arc::new(PageScene {
            width: width as f32,
            height: height as f32,
            items: vec![Item::Image {
                width,
                height,
                rgba,
                matrix: [1., 0., 0., 1., 0., 0.],
            }],
        })
    }

    fn bytes_of(page: &PageScene) -> &[u8] {
        match &page.items[0] {
            Item::Image { rgba, .. } => rgba,
            _ => unreachable!(),
        }
    }

    fn cache_with(budget: usize) -> ImageBlobCache {
        ImageBlobCache {
            budget,
            reuse_tiles: true,
            state: Mutex::new(State::default()),
        }
    }

    #[test]
    fn a_live_scene_reuses_its_bytes_and_a_dead_one_never_does() {
        let cache = cache_with(1 << 20);
        let scene = page(16, 16);
        let rgba = bytes_of(&scene);
        let source = cache.for_scene(&scene);
        let first = source.blob(16, 16, rgba);
        let second = source.blob(16, 16, rgba);
        assert_eq!(
            first.id(),
            second.id(),
            "the same image must share one blob"
        );
        drop(scene);
        let replacement = page(16, 16);
        let source = cache.for_scene(&replacement);
        let third = source.blob(16, 16, bytes_of(&replacement));
        assert_ne!(
            first.id(),
            third.id(),
            "a new scene must copy its own bytes"
        );
    }

    #[test]
    fn the_budget_evicts_and_oversized_images_are_not_kept() {
        let cache = cache_with(4096);
        let scene = page(16, 16); // 1024 bytes
        let source = cache.for_scene(&scene);
        let a = source.blob(16, 16, bytes_of(&scene));
        let b = source.blob(16, 16, bytes_of(&scene));
        assert_eq!(a.id(), b.id());
        assert_eq!(cache.stats(), (1024, 1));
        let big = page(64, 64); // 16384 bytes, over budget
        let source = cache.for_scene(&big);
        let oversized = source.blob(64, 64, bytes_of(&big));
        assert!(oversized.len() > 4096);
        assert_eq!(
            cache.stats(),
            (1024, 1),
            "an entry over budget is not retained"
        );
    }

    #[test]
    fn cached_lookup_never_creates_a_payload_or_matches_another_scene() {
        let cache = cache_with(4096);
        let scene = page(16, 16);
        let source = cache.for_scene(&scene);
        assert!(source.cached_blob(16, 16, bytes_of(&scene)).is_none());
        assert_eq!(cache.stats(), (0, 0));
        let blob = source.blob(16, 16, bytes_of(&scene));
        assert_eq!(
            source.cached_blob(16, 16, bytes_of(&scene)).unwrap().id(),
            blob.id()
        );
        assert!(source.cached_blob(8, 32, bytes_of(&scene)).is_none());
        let replacement = page(16, 16);
        assert!(
            cache
                .for_scene(&replacement)
                .cached_blob(16, 16, bytes_of(&replacement))
                .is_none()
        );
        assert_eq!(cache.stats(), (1024, 1));
    }

    #[test]
    fn a_disabled_cache_copies_every_time() {
        let cache = cache_with(0);
        let scene = page(16, 16);
        let source = cache.for_scene(&scene);
        let first = source.blob(16, 16, bytes_of(&scene));
        let second = source.blob(16, 16, bytes_of(&scene));
        assert_ne!(first.id(), second.id());
        assert_eq!(cache.stats(), (0, 0));
    }
}
