//! Compare the official serial and pooled CPU dispatchers, with identical scene/pixels.
//! `cargo run --release -p kitab-render-cpu --example cpu_bench -- [report.txt] [heavy.pdf]`
use kitab_pdf_scene::{PageScene, device::compile_page, hayro_syntax::Pdf};
use kitab_render_cpu::native::{SceneOptions, render_into, render_into_with_settings};
use std::{
    fmt::Write as _,
    path::{Path, PathBuf},
    time::Instant,
};
use vello_cpu::RenderSettings;

fn fixture(name: &str) -> PathBuf {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../..");
    [
        root.join("spike/kitab/tests/fixtures/pdf").join(name),
        root.join("spike/fixtures").join(name),
    ]
    .into_iter()
    .find(|p| p.is_file())
    .expect("benchmark fixture")
}
fn compile(path: &Path, page: usize) -> PageScene {
    let pdf = Pdf::new(std::fs::read(path).unwrap()).unwrap();
    compile_page(&pdf, page).unwrap().0
}
fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args().skip(1);
    let output = args.next();
    let heavy = args.next();
    let threads = std::thread::available_parallelism()?.get().min(255);
    let mut report = format!(
        "CPU pipeline benchmark: hardware_threads={threads} simd={:?}\n",
        RenderSettings::default().level
    );
    println!("{report}");
    let cases = [
        ("01-text-outline.pdf", 1.0),
        ("01-text-outline.pdf", 2.0),
        ("01-text-outline.pdf", 4.0),
        ("10-scanned-and-images.pdf", 2.0),
        ("a0-poster.pdf", 1.0),
        ("a0-poster.pdf", 2.0),
    ];
    for (name, scale) in cases {
        run_case(
            name,
            &compile(&fixture(name), 0),
            scale,
            threads,
            &mut report,
        )?;
    }
    if let Some(path) = heavy {
        let scene = compile(Path::new(&path), 6);
        run_case("ZZZ4-page7", &scene, 1.0, threads, &mut report)?;
    }
    if let Some(output) = output {
        std::fs::write(output, report)?;
    }
    Ok(())
}
fn run_case(
    name: &str,
    scene: &PageScene,
    scale: f64,
    available: usize,
    report: &mut String,
) -> Result<(), Box<dyn std::error::Error>> {
    let options = SceneOptions {
        scale,
        white_background: true,
    };
    let width = (f64::from(scene.width) * scale).round().max(1.0) as usize;
    let height = (f64::from(scene.height) * scale).round().max(1.0) as usize;
    let mut reference = vec![0; width * height * 4];
    render_into_with_settings(
        scene,
        &options,
        &mut reference,
        RenderSettings {
            num_threads: 0,
            ..Default::default()
        },
    );
    let mut buffer = vec![0; reference.len()];
    for workers in [0, 4, 8, 12, 24, usize::MAX] {
        if workers != usize::MAX && workers > available {
            continue;
        }
        let draw = |buffer: &mut [u8]| {
            if workers == usize::MAX {
                render_into(scene, &options, buffer);
            } else {
                render_into_with_settings(
                    scene,
                    &options,
                    buffer,
                    RenderSettings {
                        num_threads: workers as u16,
                        ..Default::default()
                    },
                );
            }
        };
        let start = Instant::now();
        draw(&mut buffer);
        let first = start.elapsed().as_secs_f64() * 1000.0;
        let mut samples = Vec::new();
        for _ in 0..7 {
            let start = Instant::now();
            draw(&mut buffer);
            samples.push(start.elapsed().as_secs_f64() * 1000.0);
            std::hint::black_box(&buffer);
        }
        samples.sort_by(f64::total_cmp);
        let changed = buffer
            .iter()
            .zip(&reference)
            .filter(|(a, b)| a != b)
            .count();
        let max = buffer
            .iter()
            .zip(&reference)
            .map(|(a, b)| a.abs_diff(*b))
            .max()
            .unwrap_or(0);
        let label = if workers == usize::MAX {
            "auto".to_string()
        } else {
            workers.to_string()
        };
        let line = format!(
            "{name} scale={scale} pixels={} items={} workers={label} first_ms={first:.3} median_ms={:.3} best_ms={:.3} changed_channels={changed} max_diff={max}\n",
            width * height,
            scene.items.len(),
            samples[3],
            samples[0]
        );
        print!("{line}");
        report.write_str(&line)?;
        assert_eq!(
            max, 0,
            "parallel dispatcher changed pixels: {name}, workers={label}"
        );
    }
    Ok(())
}
