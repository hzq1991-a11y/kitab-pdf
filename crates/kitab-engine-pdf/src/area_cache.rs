//! Selected Area levels shared by CPU/GPU and distinct tiles of a compiled page.
use super::*;
use kitab_pdf_scene::{Item, PageScene, Paint};
use std::sync::Weak;

// A separate, strict image-byte allowance plus a four-level count bound.
// Paths and other cloned geometry are count-bounded, not included in this allowance.
// Source scenes keep their existing 256 MiB image budget.
const AREA_CACHE_BYTES: usize = 64 << 20;
const AREA_CACHE_LEVELS: usize = 4;

struct AreaLevel {
    page: u32,
    source: Weak<PageScene>,
    scale: u64,
    scene: Arc<PageScene>,
    bytes: usize,
}

#[derive(Default)]
pub(super) struct AreaCache {
    levels: VecDeque<AreaLevel>,
    bytes: usize,
}

impl AreaCache {
    #[cfg(test)]
    pub(super) fn len(&self) -> usize {
        self.levels.len()
    }

    pub(super) fn remove_page(&mut self, page: u32) {
        self.levels.retain(|level| level.page != page);
        self.bytes = self.levels.iter().map(|level| level.bytes).sum();
    }

    pub(super) fn get(&mut self, source: &Arc<PageScene>, scale: f64) -> Option<Arc<PageScene>> {
        let index = self.levels.iter().position(|level| {
            level.scale == scale.to_bits() && level.source.ptr_eq(&Arc::downgrade(source))
        })?;
        let level = self.levels.remove(index)?;
        let scene = Arc::clone(&level.scene);
        self.levels.push_back(level);
        Some(scene)
    }

    pub(super) fn insert(
        &mut self,
        page: u32,
        source: &Arc<PageScene>,
        scale: f64,
        scene: Arc<PageScene>,
    ) {
        let bytes = image_bytes(&scene.items);
        // Never retain an oversized exception, even as the only level.
        if bytes > AREA_CACHE_BYTES {
            return;
        }
        while self.levels.len() >= AREA_CACHE_LEVELS || self.bytes + bytes > AREA_CACHE_BYTES {
            let Some(old) = self.levels.pop_front() else {
                break;
            };
            self.bytes -= old.bytes;
        }
        self.bytes += bytes;
        self.levels.push_back(AreaLevel {
            page,
            source: Arc::downgrade(source),
            scale: scale.to_bits(),
            scene,
            bytes,
        });
    }
}

pub(super) fn image_bytes(items: &[Item]) -> usize {
    items
        .iter()
        .map(|item| match item {
            Item::Image { rgba, .. } => rgba.len(),
            Item::Fill { paint, .. } | Item::Stroke { paint, .. } | Item::Glyph { paint, .. } => {
                match paint {
                    Paint::Image { rgba, .. } => rgba.len(),
                    _ => 0,
                }
            }
            Item::PushMask(mask) => image_bytes(&mask.items),
            _ => 0,
        })
        .fold(0usize, usize::saturating_add)
}

pub(super) fn area_scene_when(
    doc: &Doc,
    page: u32,
    source: Arc<PageScene>,
    scale: f64,
    settings: u64,
    check: &kitab_render_gpu::RenderCheck<'_>,
) -> Result<Option<Arc<PageScene>>, String> {
    if !check() {
        return Ok(None);
    }
    if settings & 12 != 8 {
        return Ok(Some(source));
    }
    // Keep this lock through filtering, just as compilation does: concurrent tile
    // misses share one filter. No GPU lock is held, and settings updates stay atomic.
    let mut cache = doc
        .scenes
        .lock()
        .map_err(|_| "scene cache lock is poisoned".to_string())?;
    if !check() {
        return Ok(None);
    }
    let current_source = cache.image_settings == settings
        && cache
            .pages
            .get(&page)
            .is_some_and(|cached| Arc::ptr_eq(&cached.scene, &source));
    if current_source && cache.pages[&page].info.image_bytes == 0 {
        return Ok(Some(source));
    }
    let enabled = std::env::var_os("KITAB_PDF_NO_AREA_CACHE").is_none();
    if current_source && enabled {
        if let Some(scene) = cache.area.get(&source, scale) {
            return Ok(check().then_some(scene));
        }
    }
    let Some(filtered) = kitab_pdf_scene::sampling::area_scene_with_check(&source, scale, check)
    else {
        return Ok(None);
    };
    if !check() {
        return Ok(None);
    }
    let filtered = Arc::new(filtered);
    if current_source && enabled {
        cache
            .area
            .insert(page, &source, scale, Arc::clone(&filtered));
    }
    if !check() {
        if current_source && enabled {
            cache.area.levels.retain(|level| {
                !(level.scale == scale.to_bits()
                    && level.source.ptr_eq(&Arc::downgrade(&source)))
            });
            cache.area.bytes = cache.area.levels.iter().map(|level| level.bytes).sum();
        }
        return Ok(None);
    }
    Ok(Some(filtered))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scan() -> Arc<PageScene> {
        Arc::new(PageScene {
            width: 64.0,
            height: 64.0,
            items: vec![Item::Image {
                width: 64,
                height: 64,
                rgba: vec![127; 64 * 64 * 4],
                matrix: [1., 0., 0., 1., 0., 0.],
            }],
        })
    }

    #[test]
    fn exact_scale_source_identity_lru_and_strict_budget() {
        let source = scan();
        let other = scan();
        let mut cache = AreaCache::default();
        let output = scan();
        cache.insert(0, &source, 0.25, output.clone());
        assert!(Arc::ptr_eq(&cache.get(&source, 0.25).unwrap(), &output));
        assert!(cache.get(&other, 0.25).is_none());
        assert!(
            cache
                .get(&source, f64::from_bits(0.25f64.to_bits() + 1))
                .is_none()
        );
        for i in 1..=4 {
            cache.insert(i, &source, f64::from(i), scan());
        }
        assert!(cache.get(&source, 0.25).is_none());
        assert_eq!(cache.levels.len(), AREA_CACHE_LEVELS);
        cache.remove_page(2);
        assert_eq!(cache.bytes, 3 * 64 * 64 * 4);
        let huge = Arc::new(PageScene {
            width: 1.,
            height: 1.,
            items: vec![Item::Image {
                width: 1,
                height: 1,
                rgba: vec![0; AREA_CACHE_BYTES + 1],
                matrix: [1., 0., 0., 1., 0., 0.],
            }],
        });
        cache.insert(9, &other, 0.5, huge);
        assert_eq!(cache.levels.len(), 3);
        assert!(cache.bytes <= AREA_CACHE_BYTES);
    }
}
