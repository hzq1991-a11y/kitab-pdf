use std::{
    collections::VecDeque,
    sync::{
        Arc, Mutex, OnceLock, Weak,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
};

use kitab_pdf_scene::PageScene;
use vello_cpu::Pixmap;

/// One full-resolution scan page is about 108 MiB, and one automatic-decoded page
/// about 27 MiB, so the default covers the whole common page rather than a slice of it.
const DEFAULT_CACHE_BYTES: usize = 128 * 1024 * 1024;
const DEFAULT_CACHE_ENTRIES: usize = 256;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CacheStats {
    pub hits: u64,
    pub misses: u64,
    pub bytes: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ImageKey {
    /// The document that drew the image. Two documents never share a prepared
    /// copy even when their buffers happen to look alike.
    scope: u64,
    scene: usize,
    pixels: usize,
    len: usize,
    width: u16,
    height: u16,
}

struct Entry {
    owner: Weak<PageScene>,
    bytes: usize,
    prepared: OnceLock<Arc<Pixmap>>,
}

#[derive(Default)]
struct State {
    entries: VecDeque<(ImageKey, Arc<Entry>)>,
    bytes: usize,
}

struct CacheInner {
    max_bytes: usize,
    max_entries: usize,
    next_scope: AtomicU64,
    state: Mutex<State>,
    hits: AtomicU64,
    misses: AtomicU64,
}

/// The bounded LRU and its byte budget, shared by every document an engine has open.
///
/// Sharing the arena is what keeps the resident cost at one budget: before D2b each
/// document carried its own 128 MiB cache, so N open documents could retain N budgets.
/// Images are still keyed by document scope, so a hit is never served across documents.
pub struct ImageCacheArena {
    inner: Arc<CacheInner>,
}

/// One document's share of an [`ImageCacheArena`].
pub struct ImagePixmapCache {
    inner: Arc<CacheInner>,
    scope: u64,
    released: AtomicBool,
}

impl Default for ImageCacheArena {
    fn default() -> Self {
        Self::with_limits(DEFAULT_CACHE_BYTES, DEFAULT_CACHE_ENTRIES)
    }
}

impl Default for ImagePixmapCache {
    /// A private one-document arena, which keeps unit tests independent of each other.
    fn default() -> Self {
        ImageCacheArena::default().handle()
    }
}

/// One page's share of the cache: the scene supplies image identity, and the cache
/// supplies the bounded storage. Both references must outlive the render.
#[derive(Clone, Copy)]
pub struct ImageCacheContext<'a> {
    cache: &'a ImagePixmapCache,
    scene: &'a Arc<PageScene>,
}

impl<'a> ImageCacheContext<'a> {
    pub fn new(cache: &'a ImagePixmapCache, scene: &'a Arc<PageScene>) -> Self {
        Self { cache, scene }
    }

    /// Reuse the scene's premultiplied copy of this straight-alpha image.
    pub fn pixmap(&self, width: u32, height: u32, rgba: &[u8]) -> Arc<Pixmap> {
        self.cache.get(self.scene, width, height, rgba)
    }
}

impl ImageCacheArena {
    /// Read `KITAB_PDF_IMAGE_CACHE_MIB`; zero disables reuse for A/B runs.
    ///
    /// One arena serves every document of one engine, so the budget is a process-wide
    /// ceiling in the app and a per-test ceiling in the test binary.
    pub fn from_env() -> Self {
        let mib = std::env::var("KITAB_PDF_IMAGE_CACHE_MIB")
            .ok()
            .and_then(|value| value.trim().parse::<usize>().ok())
            .unwrap_or(DEFAULT_CACHE_BYTES / (1 << 20));
        if mib == 0 {
            Self::with_limits(0, 0)
        } else {
            Self::with_limits(mib.saturating_mul(1 << 20), DEFAULT_CACHE_ENTRIES)
        }
    }

    fn with_limits(max_bytes: usize, max_entries: usize) -> Self {
        Self {
            inner: Arc::new(CacheInner {
                max_bytes,
                max_entries,
                next_scope: AtomicU64::new(1),
                state: Mutex::new(State::default()),
                hits: AtomicU64::new(0),
                misses: AtomicU64::new(0),
            }),
        }
    }

    /// A fresh document scope against this arena's budget.
    pub fn handle(&self) -> ImagePixmapCache {
        ImagePixmapCache {
            inner: Arc::clone(&self.inner),
            scope: self.inner.next_scope.fetch_add(1, Ordering::Relaxed),
            released: AtomicBool::new(false),
        }
    }

    /// Reuse counters and retained bytes for the whole arena.
    pub fn stats(&self) -> CacheStats {
        stats_of(&self.inner)
    }
}

impl ImagePixmapCache {
    /// A private arena with the default limits; see [`ImageCacheArena::from_env`] for
    /// the process-wide arena the engine uses.
    pub fn from_env() -> Self {
        ImageCacheArena::from_env().handle()
    }

    /// Reuse counters and retained bytes of the arena this document draws from.
    pub fn stats(&self) -> CacheStats {
        stats_of(&self.inner)
    }

    /// Drop this document's entries. Later draws still work, uncached.
    ///
    /// Called when a document closes: without it the arena would keep a closed
    /// document's images until the LRU happened to evict them.
    pub fn release(&self) {
        if self.released.swap(true, Ordering::AcqRel) {
            return;
        }
        let mut state = lock_state(&self.inner);
        remove_scope(&mut state, self.scope);
    }

    pub fn get(&self, owner: &Arc<PageScene>, width: u32, height: u32, rgba: &[u8]) -> Arc<Pixmap> {
        let width = width.max(1) as u16;
        let height = height.max(1) as u16;
        let expected = usize::from(width) * usize::from(height) * 4;
        let cacheable = !self.released.load(Ordering::Acquire)
            && rgba.len() == expected
            && expected <= self.inner.max_bytes
            && self.inner.max_entries > 0;
        let key = ImageKey {
            scope: self.scope,
            scene: Arc::as_ptr(owner) as usize,
            pixels: rgba.as_ptr() as usize,
            len: rgba.len(),
            width,
            height,
        };

        let entry = if cacheable {
            let mut state = lock_state(&self.inner);
            prune_dead_scenes(&mut state);
            if self.released.load(Ordering::Acquire) {
                // `release` ran while this request waited for the lock.
                self.inner.misses.fetch_add(1, Ordering::Relaxed);
                None
            } else if let Some(index) = state
                .entries
                .iter()
                .position(|(candidate, _)| *candidate == key)
            {
                let same_scene = state.entries[index]
                    .1
                    .owner
                    .upgrade()
                    .is_some_and(|cached| Arc::ptr_eq(&cached, owner));
                // A freed scene can hand its address back to a new one; treat that as
                // a miss instead of serving the stale pixels.
                if !same_scene {
                    let (_, removed) = state.entries.remove(index).expect("entry index");
                    state.bytes = state.bytes.saturating_sub(removed.bytes);
                }
                if same_scene {
                    let (key, entry) = state.entries.remove(index).expect("entry index");
                    state.entries.push_back((key, Arc::clone(&entry)));
                    self.inner.hits.fetch_add(1, Ordering::Relaxed);
                    Some(entry)
                } else {
                    self.inner.misses.fetch_add(1, Ordering::Relaxed);
                    Some(insert(&mut state, &self.inner, key, owner, expected))
                }
            } else {
                self.inner.misses.fetch_add(1, Ordering::Relaxed);
                Some(insert(&mut state, &self.inner, key, owner, expected))
            }
        } else {
            self.inner.misses.fetch_add(1, Ordering::Relaxed);
            None
        };

        let prepare = || Arc::new(prepared_pixmap(width, height, rgba));
        entry.map_or_else(prepare, |entry| {
            Arc::clone(entry.prepared.get_or_init(prepare))
        })
    }
}

fn lock_state(inner: &CacheInner) -> std::sync::MutexGuard<'_, State> {
    inner
        .state
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn stats_of(inner: &CacheInner) -> CacheStats {
    let bytes = lock_state(inner).bytes;
    CacheStats {
        hits: inner.hits.load(Ordering::Relaxed),
        misses: inner.misses.load(Ordering::Relaxed),
        bytes,
    }
}

fn insert(
    state: &mut State,
    inner: &CacheInner,
    key: ImageKey,
    owner: &Arc<PageScene>,
    expected: usize,
) -> Arc<Entry> {
    while state.bytes.saturating_add(expected) > inner.max_bytes
        || state.entries.len() >= inner.max_entries
    {
        let Some((_, removed)) = state.entries.pop_front() else {
            break;
        };
        state.bytes = state.bytes.saturating_sub(removed.bytes);
    }
    let entry = Arc::new(Entry {
        owner: Arc::downgrade(owner),
        bytes: expected,
        prepared: OnceLock::new(),
    });
    state.bytes += expected;
    state.entries.push_back((key, Arc::clone(&entry)));
    entry
}

fn prune_dead_scenes(state: &mut State) {
    let mut index = 0;
    while index < state.entries.len() {
        if state.entries[index].1.owner.upgrade().is_some() {
            index += 1;
        } else {
            let (_, removed) = state.entries.remove(index).expect("entry index");
            state.bytes = state.bytes.saturating_sub(removed.bytes);
        }
    }
}

fn remove_scope(state: &mut State, scope: u64) {
    let mut index = 0;
    while index < state.entries.len() {
        if state.entries[index].0.scope == scope {
            let (_, removed) = state.entries.remove(index).expect("entry index");
            state.bytes = state.bytes.saturating_sub(removed.bytes);
        } else {
            index += 1;
        }
    }
}

/// The exact conversion the renderer needs: copy straight-alpha pixels, then premultiply.
pub(crate) fn prepared_pixmap(width: u16, height: u16, rgba: &[u8]) -> Pixmap {
    let mut pixmap = Pixmap::new(width, height);
    pixmap.data_as_u8_slice_mut().copy_from_slice(rgba);
    crate::pixels::premultiply_rgba(pixmap.data_as_u8_slice_mut());
    pixmap
}

#[cfg(test)]
mod tests {
    use super::{ImageCacheArena, ImagePixmapCache};
    use kitab_pdf_scene::{Item, PageScene};
    use std::sync::Arc;

    fn scene() -> Arc<PageScene> {
        Arc::new(PageScene {
            width: 1.0,
            height: 1.0,
            items: Vec::<Item>::new(),
        })
    }

    #[test]
    fn handles_of_one_arena_share_a_single_budget() {
        let arena = ImageCacheArena::default();
        let first = arena.handle();
        let second = arena.handle();
        let first_scene = scene();
        let second_scene = scene();
        let _ = first.get(&first_scene, 1, 1, &[1, 2, 3, 255]);
        let _ = second.get(&second_scene, 1, 1, &[4, 5, 6, 255]);
        // Both documents' images land in the same accounting.
        assert_eq!(arena.stats().bytes, 8);
        assert_eq!(first.stats().bytes, 8);
        // Counters are arena-wide, so the second handle sees both misses.
        assert_eq!(second.stats().misses, 2);
    }

    #[test]
    fn separate_arenas_do_not_share_entries_or_bytes() {
        let first = ImagePixmapCache::default();
        let second = ImagePixmapCache::default();
        let owner = scene();
        let _ = first.get(&owner, 1, 1, &[1, 2, 3, 255]);
        let _ = second.get(&owner, 1, 1, &[1, 2, 3, 255]);
        assert_eq!(first.stats().bytes, 4);
        assert_eq!(second.stats().bytes, 4);
        // Same scene and pixels, but each arena converted once.
        assert_eq!(first.stats().misses, 1);
        assert_eq!(second.stats().misses, 1);
    }

    #[test]
    fn same_scene_image_reuses_one_premultiplied_pixmap() {
        let cache = ImagePixmapCache::default();
        let owner = scene();
        let rgba = [200, 100, 50, 128];
        let first = cache.get(&owner, 1, 1, &rgba);
        let second = cache.get(&owner, 1, 1, &rgba);
        assert!(Arc::ptr_eq(&first, &second));
        assert_eq!(first.data_as_u8_slice(), &[100, 50, 25, 128]);
        assert_eq!(cache.stats().hits, 1);
        assert_eq!(cache.stats().misses, 1);
    }

    #[test]
    fn scene_identity_and_lifetime_prevent_stale_pointer_hits() {
        let cache = ImagePixmapCache::default();
        let rgba = [10, 20, 30, 255];
        let first_owner = scene();
        let first = cache.get(&first_owner, 1, 1, &rgba);
        let second = cache.get(&scene(), 1, 1, &rgba);
        assert!(!Arc::ptr_eq(&first, &second));
        drop(first_owner);
        drop(first);
        let _ = cache.get(&scene(), 1, 1, &rgba);
        assert!(cache.stats().bytes <= 8);
    }

    #[test]
    fn cache_evicts_to_its_byte_budget() {
        let arena = ImageCacheArena::with_limits(8, 8);
        let cache = arena.handle();
        let owner = scene();
        let first = [1, 2, 3, 255];
        let second = [4, 5, 6, 255, 7, 8, 9, 255];
        let _ = cache.get(&owner, 1, 1, &first);
        let _ = cache.get(&owner, 2, 1, &second);
        assert_eq!(arena.stats().bytes, 8);
        assert_eq!(arena.stats().misses, 2);
    }

    #[test]
    fn live_scope_entries_survive_another_scope_drawing() {
        let arena = ImageCacheArena::default();
        let first = arena.handle();
        let second = arena.handle();
        let first_scene = scene();
        let second_scene = scene();
        let first_pixels = [1, 2, 3, 255];
        let first_copy = first.get(&first_scene, 1, 1, &first_pixels);
        let _second = second.get(&second_scene, 1, 1, &[4, 5, 6, 255]);
        let first_again = first.get(&first_scene, 1, 1, &first_pixels);
        assert!(Arc::ptr_eq(&first_copy, &first_again));
        assert_eq!(arena.stats().bytes, 8);
    }

    #[test]
    fn another_scope_never_hits_a_live_scope_entry() {
        let arena = ImageCacheArena::default();
        let first = arena.handle();
        let second = arena.handle();
        let owner = scene();
        let pixels = [9, 8, 7, 255];
        let a = first.get(&owner, 1, 1, &pixels);
        let b = second.get(&owner, 1, 1, &pixels);
        assert!(!Arc::ptr_eq(&a, &b));
        assert_eq!(arena.stats().hits, 0);
    }

    #[test]
    fn release_drops_only_its_scope_and_stops_retaining() {
        let arena = ImageCacheArena::default();
        let first = arena.handle();
        let second = arena.handle();
        let first_scene = scene();
        let second_scene = scene();
        let pixels = [1, 2, 3, 255];
        let _ = first.get(&first_scene, 1, 1, &pixels);
        let _ = second.get(&second_scene, 1, 1, &pixels);
        assert_eq!(arena.stats().bytes, 8);

        first.release();
        assert_eq!(arena.stats().bytes, 4, "the closed document's copy is gone");

        // A draw after close still renders, but does not put bytes back.
        let after = first.get(&first_scene, 1, 1, &pixels);
        assert_eq!(after.data_as_u8_slice(), &[1, 2, 3, 255]);
        assert_eq!(arena.stats().bytes, 4);
    }

    #[test]
    fn dead_scenes_are_pruned_even_without_release() {
        let arena = ImageCacheArena::default();
        let first = arena.handle();
        let second = arena.handle();
        let first_pixels = [1, 2, 3, 255];
        let first_scene = scene();
        let _ = first.get(&first_scene, 1, 1, &first_pixels);
        assert_eq!(arena.stats().bytes, 4);
        drop(first_scene);
        let _ = second.get(&scene(), 1, 1, &[4, 5, 6, 255]);
        // The dropped scene's entry went away when the next draw pruned it.
        assert_eq!(arena.stats().bytes, 4);
    }
}
