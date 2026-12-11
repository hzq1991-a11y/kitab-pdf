//! Content-addressed reuse of decoded JBIG2 global segments.
//!
//! A PDF attaches the same `JBIG2Globals` stream to many image XObjects: on the MRC
//! test book every ten consecutive pages share one dictionary stream. Parsing it
//! rebuilds every symbol and pattern dictionary, which measured 5.5–11 ms per image —
//! 45% of the whole JBIG2 filter, paid once per page even though the bytes never
//! change.
//!
//! Keys are the decoded globals bytes compared **in full**, so a hash collision cannot
//! serve a dictionary that was built from different bytes. The budget is a small LRU
//! over distinct payloads; decoding stays deterministic, so a hit is indistinguishable
//! from a fresh parse. `KITAB_PDF_JBIG2_GLOBALS_CACHE=0` disables it for A/B runs.

/// LRU over distinct byte payloads, bounded by entry count and raw payload bytes.
pub(super) struct LruCache<V> {
    entries: Vec<Entry<V>>,
    clock: u64,
    max_entries: usize,
    max_bytes: usize,
}

struct Entry<V> {
    bytes: Vec<u8>,
    value: V,
    stamp: u64,
}

impl<V> LruCache<V> {
    pub(super) fn new(max_entries: usize, max_bytes: usize) -> Self {
        Self {
            entries: Vec::new(),
            clock: 0,
            max_entries: max_entries.max(1),
            max_bytes: max_bytes.max(1),
        }
    }

    /// Look up a payload, refreshing its recency on a hit.
    pub(super) fn get(&mut self, bytes: &[u8]) -> Option<&V> {
        self.clock = self.clock.wrapping_add(1);
        let stamp = self.clock;
        let entry = self
            .entries
            .iter_mut()
            .find(|entry| entry.bytes.as_slice() == bytes)?;
        entry.stamp = stamp;

        Some(&entry.value)
    }

    /// Insert or replace a payload, evicting the least recently used entries.
    pub(super) fn put(&mut self, bytes: &[u8], value: V) {
        if bytes.len() > self.max_bytes {
            return;
        }

        self.clock = self.clock.wrapping_add(1);

        if let Some(entry) = self
            .entries
            .iter_mut()
            .find(|entry| entry.bytes.as_slice() == bytes)
        {
            entry.value = value;
            entry.stamp = self.clock;

            return;
        }

        self.entries.push(Entry {
            bytes: bytes.to_vec(),
            value,
            stamp: self.clock,
        });

        while self.entries.len() > self.max_entries || self.total_bytes() > self.max_bytes {
            let oldest = self
                .entries
                .iter()
                .enumerate()
                .min_by_key(|(_, entry)| entry.stamp)
                .map(|(index, _)| index);

            match oldest {
                Some(index) => {
                    self.entries.remove(index);
                }
                None => break,
            }
        }
    }

    fn total_bytes(&self) -> usize {
        self.entries.iter().map(|entry| entry.bytes.len()).sum()
    }
}

#[cfg(feature = "std")]
pub(super) fn decoded_globals(
    bytes: &[u8],
) -> Option<std::sync::Arc<hayro_jbig2::Globals>> {
    use std::sync::{Arc, Mutex, OnceLock};

    // Six distinct payloads cover the page window a handful of render workers can have
    // in flight; ten-page dictionary groups mean a deeper LRU buys nothing sequential.
    const MAX_ENTRIES: usize = 6;
    const MAX_BYTES: usize = 8 << 20;

    static CACHE: OnceLock<Option<Mutex<LruCache<Arc<hayro_jbig2::Globals>>>>> = OnceLock::new();

    let cache = CACHE.get_or_init(|| {
        if std::env::var("KITAB_PDF_JBIG2_GLOBALS_CACHE").is_ok_and(|value| value == "0") {
            return None;
        }

        Some(Mutex::new(LruCache::new(MAX_ENTRIES, MAX_BYTES)))
    });

    let Some(cache) = cache else {
        return parse(bytes);
    };

    let hit = {
        let mut guard = cache.lock().unwrap_or_else(|poisoned| poisoned.into_inner());

        guard.get(bytes).map(Arc::clone)
    };

    if let Some(hit) = hit {
        return Some(hit);
    }

    let parsed = parse(bytes)?;

    cache
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .put(bytes, Arc::clone(&parsed));

    Some(parsed)
}

#[cfg(feature = "std")]
fn parse(bytes: &[u8]) -> Option<std::sync::Arc<hayro_jbig2::Globals>> {
    let settings = hayro_jbig2::DecodeSettings { strict: false };

    hayro_jbig2::Globals::new(bytes, &settings)
        .ok()
        .map(std::sync::Arc::new)
}

#[cfg(test)]
mod tests {
    use super::LruCache;

    #[test]
    fn hit_miss_and_recency() {
        let mut cache = LruCache::new(2, 1 << 20);

        cache.put(b"a", 1);
        cache.put(b"b", 2);
        assert_eq!(cache.get(b"a"), Some(&1));
        cache.put(b"c", 3); // evicts "b", the least recently used
        assert_eq!(cache.get(b"b"), None);
        assert_eq!(cache.get(b"a"), Some(&1));
        assert_eq!(cache.get(b"c"), Some(&3));
    }

    #[test]
    fn byte_budget_and_replacement() {
        let mut cache = LruCache::new(8, 10);

        cache.put(b"0123456", 1);
        cache.put(b"0123456", 2); // same payload replaces instead of duplicating
        assert_eq!(cache.get(b"0123456"), Some(&2));
        cache.put(b"0123456789", 3); // 10 bytes: fits, evicts the 7-byte entry
        assert_eq!(cache.get(b"0123456"), None);
        assert_eq!(cache.get(b"0123456789"), Some(&3));
        cache.put(b"0123456789a", 4); // over budget on its own: never stored
        assert_eq!(cache.get(b"0123456789a"), None);
        assert_eq!(cache.get(b"0123456789"), Some(&3));
    }
}
