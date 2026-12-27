//! Bounded process-wide cache of decoded glyph outlines (D114).
//!
//! PDF pages reuse the same glyph shape many times: a CJK page can draw >2000
//! glyphs that collapse to a few hundred distinct outlines. `OutlineGlyph::try_outline`
//! decodes the glyph program on every call (skrifa outline extraction + BezPath
//! construction), so repeated text pays for the same geometry again and again.
//!
//! The cache is keyed by [`OutlineGlyph::identifier().cache_key()`], which hashes
//! the font program identity and glyph id. It stores only successfully decoded
//! outlines: errors and hidden glyphs are returned unchanged (and cheap), while a
//! successful path is returned as a shared [`Arc`], so switching the cache on
//! cannot change what is recorded into a scene and repeated glyphs in a
//! [`PageScene`](crate::PageScene) do not duplicate their outline allocation.
//!
//! Memory is bounded by a byte budget (default 16 MiB; override with
//! `KITAB_GLYPH_CACHE_MB`, disable with `KITAB_GLYPH_CACHE_OFF=1`). Eviction is
//! FIFO on insertion, which keeps the hot working set of a book without an
//! intrusive LRU list or per-hit bookkeeping.

use hayro::hayro_interpret::font::{OutlineError, OutlineGlyph};
use kurbo::BezPath;
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, LazyLock, Mutex};

use crate::diagnostics::{OutlineMeta, SceneDiagnostics};

const DEFAULT_BUDGET_BYTES: usize = 16 * 1024 * 1024;
/// Approximate retained bytes per path element plus per-entry map/queue overhead.
const ELEMENT_BYTES: usize = 32;
const ENTRY_OVERHEAD_BYTES: usize = 96;

struct Entry {
    path: Arc<BezPath>,
    meta: OutlineMeta,
    bytes: usize,
}

#[derive(Default)]
struct Cache {
    entries: HashMap<u128, Entry>,
    order: VecDeque<u128>,
    bytes: usize,
    stats: GlyphCacheStats,
}

/// Counters for the outline cache, useful to probes and regression tests.
#[derive(Clone, Copy, Debug, Default)]
pub struct GlyphCacheStats {
    /// Lookups that returned a cached outline.
    pub hits: u64,
    /// Lookups that had to decode the outline (including hidden and failed glyphs).
    pub misses: u64,
    /// Outlines inserted into the cache.
    pub inserts: u64,
    /// Entries evicted to stay inside the byte budget.
    pub evictions: u64,
    /// Bytes retained by cached outlines (approximate accounting).
    pub bytes: usize,
    /// Number of cached outlines.
    pub entries: usize,
}

static CACHE: LazyLock<Mutex<Cache>> = LazyLock::new(|| Mutex::new(Cache::default()));

fn budget_bytes() -> usize {
    static BUDGET: LazyLock<usize> = LazyLock::new(|| {
        if std::env::var_os("KITAB_GLYPH_CACHE_OFF").is_some() {
            return 0;
        }
        std::env::var("KITAB_GLYPH_CACHE_MB")
            .ok()
            .and_then(|value| value.parse::<usize>().ok())
            .map_or(DEFAULT_BUDGET_BYTES, |mib| mib.saturating_mul(1024 * 1024))
    });
    *BUDGET
}

/// Return the glyph outline, reusing a decoded allocation when one is cached.
///
/// The result and its geometry are identical to `glyph.try_outline()`.
pub(crate) fn glyph_outline_observed(
    glyph: &OutlineGlyph,
    diagnostics: &mut SceneDiagnostics,
) -> Result<Option<Arc<BezPath>>, OutlineError> {
    let budget = budget_bytes();
    if budget == 0 {
        let meta = OutlineMeta::for_glyph(glyph);
        let outline = glyph.try_outline().map(|path| path.map(Arc::new));
        diagnostics.observe_outline_outcome(meta, &outline);
        return outline;
    }
    let key = glyph.identifier().cache_key();
    {
        let mut cache = CACHE.lock().unwrap_or_else(|error| error.into_inner());
        if let Some((path, meta)) = cache
            .entries
            .get(&key)
            .map(|entry| (Arc::clone(&entry.path), entry.meta))
        {
            cache.stats.hits += 1;
            drop(cache);
            let outline = Ok(Some(path));
            diagnostics.observe_outline_outcome(meta, &outline);
            return outline;
        }
        cache.stats.misses += 1;
    }
    let meta = OutlineMeta::for_glyph(glyph);
    let outline = glyph.try_outline().map(|path| path.map(Arc::new));
    diagnostics.observe_outline_outcome(meta, &outline);
    if let Ok(Some(path)) = &outline {
        let bytes = path
            .elements()
            .len()
            .saturating_mul(ELEMENT_BYTES)
            .saturating_add(ENTRY_OVERHEAD_BYTES);
        if bytes <= budget {
            let mut cache = CACHE.lock().unwrap_or_else(|error| error.into_inner());
            if !cache.entries.contains_key(&key) {
                while cache.bytes.saturating_add(bytes) > budget {
                    let Some(oldest) = cache.order.pop_front() else {
                        break;
                    };
                    if let Some(removed) = cache.entries.remove(&oldest) {
                        cache.bytes = cache.bytes.saturating_sub(removed.bytes);
                        cache.stats.evictions += 1;
                    }
                }
                cache.bytes = cache.bytes.saturating_add(bytes);
                cache.entries.insert(
                    key,
                    Entry {
                        path: Arc::clone(path),
                        meta,
                        bytes,
                    },
                );
                cache.order.push_back(key);
                cache.stats.inserts += 1;
            }
        }
    }
    outline
}

/// Snapshot the outline cache counters and occupancy.
pub fn glyph_cache_stats() -> GlyphCacheStats {
    let cache = CACHE.lock().unwrap_or_else(|error| error.into_inner());
    GlyphCacheStats {
        bytes: cache.bytes,
        entries: cache.entries.len(),
        ..cache.stats
    }
}

/// Drop every cached outline and reset the counters.
///
/// Intended for probes and tests that want to measure a cold start.
pub fn clear_glyph_cache() {
    let mut cache = CACHE.lock().unwrap_or_else(|error| error.into_inner());
    cache.entries.clear();
    cache.order.clear();
    cache.bytes = 0;
    cache.stats = GlyphCacheStats::default();
}
