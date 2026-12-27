//! Pure decisions and explicit overrides for the adaptive CPU/GPU route.

use super::*;

#[test]
fn auto_routes_only_large_image_free_whole_pages_on_integrated_adapters() {
    let large = kitab_render_gpu::scene::MAX_ITEMS + 1;
    assert!(auto_prefers_cpu(
        RendererPolicy::Auto,
        true,
        large,
        false,
        false
    ));
    // One condition missing keeps the established GPU-first route.
    assert!(!auto_prefers_cpu(
        RendererPolicy::Auto,
        false,
        large,
        false,
        false
    ));
    assert!(!auto_prefers_cpu(
        RendererPolicy::Auto,
        true,
        kitab_render_gpu::scene::MAX_ITEMS,
        false,
        false
    ));
    assert!(!auto_prefers_cpu(
        RendererPolicy::Auto,
        true,
        large,
        true,
        false
    ));
    assert!(!auto_prefers_cpu(
        RendererPolicy::Auto,
        true,
        large,
        false,
        true
    ));
    assert!(!auto_prefers_cpu(
        RendererPolicy::Gpu,
        true,
        large,
        false,
        false
    ));
    assert!(!auto_prefers_cpu(
        RendererPolicy::Cpu,
        true,
        large,
        false,
        false
    ));
}

#[test]
fn renderer_policy_codes_round_trip_and_default_to_auto() {
    for policy in [
        RendererPolicy::Auto,
        RendererPolicy::Gpu,
        RendererPolicy::Cpu,
    ] {
        assert_eq!(RendererPolicy::from_code(policy.code()), policy);
    }
    assert_eq!(RendererPolicy::from_code(255), RendererPolicy::Auto);
}

fn fixture() -> PathBuf {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    [
        "../../../spike/kitab-integration/tests/fixtures/pdf/01-text-outline.pdf",
        "../../../spike/kitab/tests/fixtures/pdf/01-text-outline.pdf",
        "../../../dist/fixtures/01-text-outline.pdf",
    ]
    .into_iter()
    .map(|relative| root.join(relative))
    .find(|path| path.is_file())
    .expect("01-text-outline.pdf is required for renderer policy tests")
}

#[test]
fn explicit_cpu_policy_bypasses_shared_gpu_rendering() {
    let engine = PdfSceneEngine::new();
    engine.set_renderer_policy(RendererPolicy::Cpu);
    assert_eq!(engine.renderer_policy(), RendererPolicy::Cpu);
    let (doc, _) = engine.open(&fixture(), None).expect("open fixture");
    let request = RenderRequest {
        page: 0,
        scale: 0.25,
        rotation: 0,
        tile: None,
        generation: 0,
    };
    let rendered = engine
        .render_shared(doc, request)
        .expect("CPU shared render")
        .expect("a rendered page");
    assert!(matches!(rendered, Rendered::Bytes(_)));
    assert_eq!(engine.gpu_counts(), (0, 0));
    assert_eq!(engine.gpu_policy_skips(), 0);
    engine.close(doc);
}

#[test]
fn router_forwards_the_renderer_policy_and_returns_cpu_bytes() {
    let engine = RoutingEngine::new(
        PdfSceneEngine::new(),
        kitab_engine_mupdf::MupdfEngine::new(1),
    );
    engine.set_renderer_policy(RendererPolicy::Cpu);
    assert_eq!(engine.renderer_policy(), RendererPolicy::Cpu);
    let (doc, _) = engine
        .open(&fixture(), None)
        .map_err(|error| format!("open fixture: {error:?}"))
        .expect("open fixture");
    let rendered = engine
        .render_shared(
            doc,
            RenderRequest {
                page: 0,
                scale: 0.25,
                rotation: 0,
                tile: None,
                generation: 0,
            },
        )
        .expect("router shared render")
        .expect("a rendered page");
    assert!(matches!(rendered, Rendered::Bytes(_)));
    engine.close(doc);
}
