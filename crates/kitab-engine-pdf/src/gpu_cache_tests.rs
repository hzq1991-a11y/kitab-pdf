//! Exact request identity and renderer-owned texture lifetime regressions.

use super::{CachedGpuPage, GpuMaskKey, GpuRenderKey, GpuResultCache, PdfSceneEngine};
use kitab_core::{RenderRequest, Rendered, SharedPage, TilePx};
use kitab_ui::engine::{DocEngine, DocHandle};
use std::path::{Path, PathBuf};

fn request(tile: Option<TilePx>) -> RenderRequest {
    RenderRequest {
        page: 0,
        scale: 1.0,
        rotation: 0,
        tile,
        generation: 0,
    }
}

#[test]
fn keys_include_exact_pixels_and_contrast_but_not_view_generation() {
    let original = request(None);
    let base = GpuRenderKey::new(1, &original, None);
    let mut changed = original;
    changed.generation = 7;
    assert_eq!(base, GpuRenderKey::new(1, &changed, None));
    changed.scale = f32::from_bits(original.scale.to_bits() + 1);
    assert_ne!(base, GpuRenderKey::new(1, &changed, None));
    changed = original;
    changed.page = 1;
    assert_ne!(base, GpuRenderKey::new(1, &changed, None));
    changed = original;
    changed.rotation = 90;
    assert_ne!(base, GpuRenderKey::new(1, &changed, None));
    assert_ne!(base, GpuRenderKey::new(2, &original, None));
    let tile = TilePx {
        x: 3,
        y: 5,
        w: 64,
        h: 65,
    };
    let tiled = GpuRenderKey::new(1, &request(Some(tile)), None);
    assert_ne!(base, tiled);
    for different in [
        TilePx { x: 4, ..tile },
        TilePx { y: 6, ..tile },
        TilePx { w: 65, ..tile },
        TilePx { h: 66, ..tile },
    ] {
        assert_ne!(tiled, GpuRenderKey::new(1, &request(Some(different)), None));
    }
    let masked = GpuRenderKey::new(1, &original, Some(GpuMaskKey::new(0.65, 1.35)));
    assert_ne!(base, masked);
    assert_ne!(
        masked,
        GpuRenderKey::new(1, &original, Some(GpuMaskKey::new(0.7, 1.35)))
    );
    assert_ne!(
        masked,
        GpuRenderKey::new(1, &original, Some(GpuMaskKey::new(0.65, 1.4)))
    );
    changed = original;
    changed.scale = 0.001;
    let clamped = GpuRenderKey::new(1, &changed, None);
    changed.scale = 0.01;
    assert_eq!(clamped, GpuRenderKey::new(1, &changed, None));
}

#[test]
fn metadata_is_bounded_lru_and_document_scoped() {
    let mut cache = GpuResultCache::default();
    let image = kitab_render_gpu::PageImage {
        handle: 1,
        width: 1,
        height: 1,
        mask: None,
    };
    let page = CachedGpuPage { image, token: 1 };
    let original = request(None);
    for index in 0..GpuResultCache::MAX_ENTRIES {
        let req = RenderRequest {
            page: index as u32,
            ..original
        };
        cache.insert(GpuRenderKey::new(1, &req, None), page);
    }
    let first = GpuRenderKey::new(1, &original, None);
    cache.touch(first);
    cache.insert(GpuRenderKey::new(2, &original, None), page);
    assert_eq!(cache.entries.len(), GpuResultCache::MAX_ENTRIES);
    assert_eq!(cache.order.len(), GpuResultCache::MAX_ENTRIES);
    assert!(cache.entries.contains_key(&first));
    let second = RenderRequest {
        page: 1,
        ..original
    };
    assert!(
        !cache
            .entries
            .contains_key(&GpuRenderKey::new(1, &second, None))
    );
    cache.remove_doc(1);
    assert_eq!(cache.entries.len(), 1);
    assert!(cache.order.iter().all(|key| key.doc == 2));
    cache.clear();
    assert!(cache.entries.is_empty());
    assert!(cache.order.is_empty());
}

fn fixture() -> PathBuf {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    [
        "../../../spike/kitab/tests/fixtures/pdf/03-forms.pdf",
        "../../../dist/fixtures/03-forms.pdf",
    ]
    .into_iter()
    .map(|relative| root.join(relative))
    .find(|path| path.is_file())
    .expect("03-forms.pdf is required for the GPU cache regression")
}

fn shared(engine: &PdfSceneEngine, doc: DocHandle, req: RenderRequest) -> SharedPage {
    match engine
        .render_shared(doc, req)
        .expect("render_shared")
        .expect("current request")
    {
        Rendered::Shared(image) => image,
        Rendered::Bytes(_) => panic!("the warmed GPU should render this fixture"),
    }
}

#[test]
fn close_marks_retained_document_and_rejects_old_gpu_request() {
    let engine = PdfSceneEngine::new();
    let (doc, _) = engine.open(&fixture(), None).expect("open");
    let retained = engine.doc(doc).expect("retained document");
    engine.close(doc);
    assert!(retained.closed.load(std::sync::atomic::Ordering::Acquire));
    assert!(engine.doc(doc).is_none());
    assert!(matches!(
        engine.render_on_gpu_document(
            doc,
            &retained,
            &request(None),
            &(std::sync::Arc::new(|| true) as crate::Wanted)
        ),
        super::GpuAttempt::Cancelled
    ));
}

#[test]
fn a_page_that_became_unsupported_cannot_be_served_from_the_gpu_cache() {
    let engine = PdfSceneEngine::new();
    engine.warm_gpu();
    let (doc, _) = engine.open(&fixture(), None).expect("open");
    let whole = request(None);
    let _first = shared(&engine, doc, whole);
    assert_eq!(engine.gpu_cache_hits(), 0);
    engine
        .doc(doc)
        .unwrap()
        .unsupported_pages
        .lock()
        .unwrap()
        .insert(0, "missing glyph outline");
    let result = engine.render_shared(doc, whole);
    assert!(
        !matches!(result, Ok(Some(Rendered::Shared(_)))),
        "a known-incomplete page must not return its earlier texture"
    );
    assert_eq!(
        engine.gpu_cache_hits(),
        0,
        "the cache hit counter must not advance for a rejected page"
    );
}

#[test]
fn repeated_pages_and_tiles_reuse_only_live_allocations_and_redraw_after_release() {
    let engine = PdfSceneEngine::new();
    engine.warm_gpu();
    let (doc, _) = engine.open(&fixture(), None).expect("open");
    let whole = request(None);
    let first = shared(&engine, doc, whole);
    assert_eq!(engine.gpu_counts(), (1, 0));
    assert_eq!(engine.gpu_cache_hits(), 0);
    // A completed GPU result remains useful after the CPU scene is evicted.
    {
        let document = engine.doc(doc).unwrap();
        let mut scenes = document.scenes.lock().unwrap();
        scenes.pages.clear();
        scenes.order.clear();
    }
    let second = shared(
        &engine,
        doc,
        RenderRequest {
            generation: 1,
            ..whole
        },
    );
    assert_eq!(first, second);
    assert_eq!(engine.gpu_counts(), (1, 0));
    assert_eq!(engine.gpu_cache_hits(), 1);
    assert!(
        engine
            .doc(doc)
            .unwrap()
            .scenes
            .lock()
            .unwrap()
            .pages
            .is_empty()
    );

    // Adjacent exact scales may round to the same size, but must still draw.
    let nearby = RenderRequest {
        scale: f32::from_bits(1.0_f32.to_bits() + 1),
        ..whole
    };
    let other_scale = shared(&engine, doc, nearby);
    assert_eq!(
        (other_scale.width, other_scale.height),
        (first.width, first.height)
    );
    assert_eq!(engine.gpu_counts(), (2, 0));
    assert_eq!(shared(&engine, doc, whole), first);
    assert_eq!(engine.gpu_counts(), (2, 0));
    assert_eq!(engine.gpu_cache_hits(), 2);

    let tile = TilePx {
        x: 120,
        y: 160,
        w: 128,
        h: 96,
    };
    let tile_req = request(Some(tile));
    let first_tile = shared(&engine, doc, tile_req);
    assert_eq!(engine.gpu_counts(), (3, 0));
    assert_eq!(first_tile, shared(&engine, doc, tile_req));
    assert_eq!(engine.gpu_counts(), (3, 0));
    assert_eq!(engine.gpu_cache_hits(), 3);
    let shifted = request(Some(TilePx {
        x: tile.x + 1,
        ..tile
    }));
    shared(&engine, doc, shifted);
    assert_eq!(engine.gpu_counts(), (4, 0));
    let resized = request(Some(TilePx {
        w: tile.w + 1,
        ..tile
    }));
    shared(&engine, doc, resized);
    assert_eq!(engine.gpu_counts(), (5, 0));

    let (second_doc, _) = engine.open(&fixture(), None).expect("second open");
    shared(&engine, second_doc, whole);
    assert_eq!(
        engine.gpu_counts(),
        (6, 0),
        "documents cannot share cached identities"
    );
    engine.close(doc);
    assert!(engine.render_shared(doc, whole).is_err());
    assert!(
        engine
            .gpu
            .lock()
            .unwrap()
            .results
            .entries
            .keys()
            .all(|key| key.doc != doc)
    );

    // The reaper uses this same release path. Reinsert stale metadata on purpose
    // so the following request must also exercise the allocation-token check.
    let (key, stale) = {
        let gpu = engine.gpu.lock().unwrap();
        gpu.results
            .entries
            .iter()
            .find(|(key, _)| key.doc == second_doc && key.tile.is_none())
            .map(|(key, page)| (*key, *page))
            .unwrap()
    };
    assert!(engine.release_gpu_textures() > 0);
    {
        let mut gpu = engine.gpu.lock().unwrap();
        assert!(gpu.results.entries.is_empty());
        assert_eq!(gpu.renderer.as_ref().unwrap().page_count(), 0);
        gpu.results.insert(key, stale);
    }
    let after_release = shared(&engine, second_doc, whole);
    assert_eq!(engine.gpu_counts(), (7, 0));
    assert_eq!(engine.gpu_cache_hits(), 3);
    {
        let gpu = engine.gpu.lock().unwrap();
        assert_ne!(
            gpu.renderer
                .as_ref()
                .unwrap()
                .page_token(&kitab_render_gpu::PageImage {
                    handle: after_release.handle,
                    width: after_release.width,
                    height: after_release.height,
                    mask: after_release.mask,
                }),
            Some(stale.token)
        );
    }
    assert_eq!(shared(&engine, second_doc, whole), after_release);
    assert_eq!(engine.gpu_counts(), (7, 0));
    assert_eq!(engine.gpu_cache_hits(), 4);

    // Renderer-side eviction can happen independently of the metadata index.
    engine
        .gpu
        .lock()
        .unwrap()
        .renderer
        .as_mut()
        .unwrap()
        .clear();
    shared(&engine, second_doc, whole);
    assert_eq!(engine.gpu_counts(), (8, 0));
    assert_eq!(engine.gpu_cache_hits(), 4);
    engine.set_gpu_cache_enabled(false);
    shared(&engine, second_doc, whole);
    shared(&engine, second_doc, whole);
    assert_eq!(
        engine.gpu_counts(),
        (10, 0),
        "uncached benchmarks must do real draws"
    );
    assert_eq!(engine.gpu_cache_hits(), 4);
    assert_eq!(
        engine.gpu_readbacks(),
        0,
        "the display path never reads pixels back"
    );
}
