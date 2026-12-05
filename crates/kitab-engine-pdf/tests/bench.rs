//! Phase timings for the native PDF path: compile, render, tiles.
//!
//! Run with `cargo test --release -p kitab-engine-pdf --test bench -- --nocapture`.
//! The numbers drive which part of the pipeline is worth optimising next, so keep the
//! fixtures and the scales stable between runs.

use kitab_core::{RenderRequest, TilePx};
use kitab_engine_pdf::PdfSceneEngine;
use kitab_pdf_scene::device::compile_page;
use kitab_pdf_scene::hayro_syntax::Pdf;
use kitab_render_cpu::native::{SceneOptions, render_scene, render_scene_region};
use kitab_ui::engine::DocEngine;
use std::path::{Path, PathBuf};
use std::time::Instant;

fn fixture(name: &str) -> Option<PathBuf> {
    for candidate in [
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../../spike/kitab/tests/fixtures/pdf")
            .join(name),
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../../spike/fixtures")
            .join(name),
    ] {
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

/// Median of a few runs keeps scheduler noise out of the table.
fn median(mut samples: Vec<f64>) -> f64 {
    samples.sort_by(f64::total_cmp);
    samples[samples.len() / 2]
}

#[test]
fn phase_timings() {
    let cases = [
        ("01-text-outline.pdf", 0usize),
        ("03-forms.pdf", 0),
        ("07-unicode-rtl.pdf", 0),
        ("10-scanned-and-images.pdf", 0),
        ("a0-poster.pdf", 0),
    ];
    println!(
        "{:<26} {:>7} {:>9} {:>9} {:>9} {:>9} {:>9}",
        "fixture", "items", "compile", "sc@1x", "sc@2x", "tile@4x", "engine@2x"
    );
    for (name, page) in cases {
        let Some(path) = fixture(name) else { continue };
        let bytes = std::fs::read(&path).unwrap();
        let pdf = Pdf::new(bytes).unwrap();

        let mut compile_ms = Vec::new();
        let mut scene = None;
        for _ in 0..5 {
            let started = Instant::now();
            let (compiled, _) = compile_page(&pdf, page).unwrap();
            compile_ms.push(started.elapsed().as_secs_f64() * 1000.0);
            if scene.is_none() {
                scene = Some(compiled);
            } else {
                std::hint::black_box(&compiled);
            }
        }
        let scene = scene.unwrap();

        let mut render_at = |scale: f64| {
            let mut samples = Vec::new();
            for _ in 0..5 {
                let started = Instant::now();
                let pixmap = render_scene(
                    &scene,
                    &SceneOptions {
                        scale,
                        white_background: true,
                    },
                );
                samples.push(started.elapsed().as_secs_f64() * 1000.0);
                std::hint::black_box(pixmap.width());
            }
            median(samples)
        };
        let at_1x = render_at(1.0);
        let at_2x = render_at(2.0);

        // A tile at 4x: the cost the reader pays per tile when zoomed in.
        let mut tile_samples = Vec::new();
        for _ in 0..5 {
            let started = Instant::now();
            let pixmap = render_scene_region(
                &scene,
                &SceneOptions {
                    scale: 4.0,
                    white_background: true,
                },
                (0.0, 0.0, 128.0, 128.0),
            );
            tile_samples.push(started.elapsed().as_secs_f64() * 1000.0);
            std::hint::black_box(pixmap.width());
        }
        let tile = median(tile_samples);

        // End to end through the engine, including the bitmap conversion the UI pays.
        let engine = PdfSceneEngine::new();
        let (handle, _) = engine.open(&path, None).unwrap();
        let mut engine_samples = Vec::new();
        for _ in 0..5 {
            let started = Instant::now();
            let bitmap = engine
                .render(
                    handle,
                    RenderRequest {
                        page: page as u32,
                        scale: 2.0,
                        rotation: 0,
                        tile: None,
                        generation: 0,
                    },
                )
                .unwrap()
                .unwrap();
            engine_samples.push(started.elapsed().as_secs_f64() * 1000.0);
            std::hint::black_box(bitmap.width);
        }
        let mut tile_engine = Vec::new();
        for _ in 0..5 {
            let started = Instant::now();
            let bitmap = engine
                .render(
                    handle,
                    RenderRequest {
                        page: page as u32,
                        scale: 4.0,
                        rotation: 0,
                        tile: Some(TilePx {
                            x: 512,
                            y: 512,
                            w: 512,
                            h: 512,
                        }),
                        generation: 0,
                    },
                )
                .unwrap()
                .unwrap();
            tile_engine.push(started.elapsed().as_secs_f64() * 1000.0);
            std::hint::black_box(bitmap.width);
        }
        engine.close(handle);
        println!(
            "{:<26} {:>7} {:>8.2}ms {:>8.2}ms {:>8.2}ms {:>8.2}ms {:>8.2}ms  (tile via engine {:.2}ms)",
            name,
            scene.items.len(),
            median(compile_ms),
            at_1x,
            at_2x,
            tile,
            median(engine_samples),
            median(tile_engine)
        );
    }
}
