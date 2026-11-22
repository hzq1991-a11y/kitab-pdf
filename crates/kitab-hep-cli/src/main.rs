//! `hep` — inspect and verify HEP archives with the kitab-pdf reader.
//!
//! ```text
//! hep info   <file.hep>...   container summary: version, entries, chunks, codecs
//! hep names  <file.hep>      entry names, one per line
//! hep verify <file.hep>...   parse + decode every entry (CRC) + decode the scene
//! hep scene  <file.hep>...   manifest counts and decoded section statistics
//! hep render <file.hep> [--page N] [--scale S] [--out out.png]
//!                           rasterize one page with kitab-render-cpu
//! ```

use kitab_hep::codec;
use kitab_hep::container::HepFile;
use kitab_hep::scene::DecodedScene;
use kitab_render_cpu::{RenderOptions, page_rect, render_page};
use std::collections::BTreeMap;
use std::process::ExitCode;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let Some((command, files)) = args.split_first() else {
        eprintln!("{USAGE}");
        return ExitCode::from(2);
    };
    if command == "compare-pdf" {
        return match compare_pdf(files) {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => {
                eprintln!("{error}");
                ExitCode::FAILURE
            }
        };
    }
    if command == "render" || command == "render-pdf" {
        let result = if command == "render" {
            render(files)
        } else {
            render_pdf(files)
        };
        return match result {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => {
                eprintln!("{error}");
                ExitCode::FAILURE
            }
        };
    }
    if files.is_empty() {
        eprintln!("{USAGE}");
        return ExitCode::from(2);
    }
    let mut failed = 0usize;
    for path in files {
        let result = match command.as_str() {
            "info" => info(path),
            "names" => names(path),
            "verify" => verify(path),
            "scene" => scene(path),
            "help" | "-h" | "--help" => {
                println!("{USAGE}");
                return ExitCode::SUCCESS;
            }
            other => {
                eprintln!("unknown command {other:?}\n{USAGE}");
                return ExitCode::from(2);
            }
        };
        if let Err(error) = result {
            eprintln!("{path}: {error}");
            failed += 1;
        }
    }
    if failed == 0 {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

const USAGE: &str = "usage: hep <info|names|verify|scene> <file.hep>...";

type CliResult = Result<(), Box<dyn std::error::Error>>;

fn open(path: &str) -> Result<Vec<u8>, Box<dyn std::error::Error>> {
    Ok(std::fs::read(path)?)
}

fn info(path: &str) -> CliResult {
    let bytes = open(path)?;
    let file = HepFile::parse(&bytes)?;
    let mut codecs: BTreeMap<u8, usize> = BTreeMap::new();
    let mut stored = 0u64;
    let mut decoded = 0u64;
    for chunk in file.chunks() {
        *codecs.entry(chunk.codec).or_default() += 1;
        stored += u64::from(chunk.stored_len);
        decoded += u64::from(chunk.decoded_len);
    }
    println!("{path}");
    println!("  version   : {}", file.version());
    println!("  entries   : {}", file.entries().len());
    println!(
        "  chunks    : {} (decoded {} B from {} B)",
        file.chunks().len(),
        decoded,
        stored
    );
    let histogram: Vec<String> = codecs
        .iter()
        .map(|(id, n)| format!("{}={n}", codec::name(*id)))
        .collect();
    println!("  codecs    : {}", histogram.join(", "));
    let mut groups: BTreeMap<&str, usize> = BTreeMap::new();
    for name in file.entry_names() {
        let top = name.split('/').next().unwrap_or(name);
        *groups.entry(top).or_default() += 1;
    }
    let groups: Vec<String> = groups.iter().map(|(k, v)| format!("{k}:{v}")).collect();
    println!("  groups    : {}", groups.join(" "));
    Ok(())
}

fn names(path: &str) -> CliResult {
    let bytes = open(path)?;
    let file = HepFile::parse(&bytes)?;
    for name in file.entry_names() {
        println!("{name}");
    }
    Ok(())
}

fn verify(path: &str) -> CliResult {
    let bytes = open(path)?;
    let file = HepFile::parse(&bytes)?;
    // Read every entry: forces decode + CRC for each distinct chunk.
    let mut payload_bytes = 0usize;
    for entry in file.entries() {
        payload_bytes += file.read_entry(entry)?.len();
    }
    let scene = DecodedScene::load(&file)?;
    println!(
        "{path}: OK v{} entries={} chunks={} payload={payload_bytes} B pages={} clips={} runs={} rasters={}",
        file.version(),
        file.entries().len(),
        file.chunks().len(),
        scene.manifest.scene.page_count,
        scene.clip_paths.as_ref().map_or(0, |c| c.paths.len()),
        scene.draw_runs.as_ref().map_or(0, |r| r.runs.len()),
        scene.raster_layers.as_ref().map_or(0, |r| r.layers.len()),
    );
    Ok(())
}

fn scene(path: &str) -> CliResult {
    let bytes = open(path)?;
    let file = HepFile::parse(&bytes)?;
    let scene = DecodedScene::load(&file)?;
    let m = &scene.manifest;
    println!("{path}");
    println!(
        "  manifest  : schema v{} pages={} paths={} segments={} glyphs={} textInstances={} maxHalfWidth={}",
        m.format_version,
        m.scene.page_count,
        m.scene.path_count,
        m.scene.segment_count,
        m.scene.text_glyph_count,
        m.scene.text_instance_count,
        m.scene.max_half_width
    );
    if let Some(clips) = &scene.clip_paths {
        let parents = clips.paths.iter().filter(|p| p.parent.is_some()).count();
        let bbox = clips
            .edges
            .iter()
            .fold(None::<[f32; 4]>, |acc, e| {
                Some(match acc {
                    None => [
                        e[0].min(e[2]),
                        e[1].min(e[3]),
                        e[0].max(e[2]),
                        e[1].max(e[3]),
                    ],
                    Some(a) => [
                        a[0].min(e[0]).min(e[2]),
                        a[1].min(e[1]).min(e[3]),
                        a[2].max(e[0]).max(e[2]),
                        a[3].max(e[1]).max(e[3]),
                    ],
                })
            })
            .unwrap_or([0.0; 4]);
        println!(
            "  clips     : {} paths ({} with parent) {} edges, bbox [{:.1},{:.1}]-[{:.1},{:.1}] pt",
            clips.paths.len(),
            parents,
            clips.edges.len(),
            bbox[0],
            bbox[1],
            bbox[2],
            bbox[3]
        );
    }
    if let Some(runs) = &scene.draw_runs {
        let mut by_kind: BTreeMap<String, usize> = BTreeMap::new();
        for run in &runs.runs {
            *by_kind.entry(format!("{:?}", run.kind)).or_default() += 1;
        }
        let summary: Vec<String> = by_kind.iter().map(|(k, v)| format!("{k}={v}")).collect();
        println!(
            "  runs      : {} ({}), span {} primitives, {} clipped, {} conditional",
            runs.runs.len(),
            summary.join(" "),
            runs.primitive_span(),
            runs.runs.iter().filter(|r| r.clip.is_some()).count(),
            runs.runs.iter().filter(|r| r.conditional.is_some()).count()
        );
    }
    if let Some(rasters) = &scene.raster_layers {
        let px: u64 = rasters
            .layers
            .iter()
            .map(|l| u64::from(l.width) * u64::from(l.height))
            .sum();
        let count = |storage| {
            rasters
                .layers
                .iter()
                .filter(|l| l.storage == storage)
                .count()
        };
        println!(
            "  rasters   : {} layers in {} atlases, {} px, mono={} jbig2={} jpx={} shared={} atlas={}",
            rasters.layers.len(),
            rasters.atlases.len(),
            px,
            count(kitab_hep::scene::Storage::Mono),
            count(kitab_hep::scene::Storage::Jbig2),
            count(kitab_hep::scene::Storage::Jpx),
            rasters.layers.iter().filter(|l| l.source.is_some()).count(),
            count(kitab_hep::scene::Storage::Atlas)
        );
        for (i, layer) in rasters.layers.iter().enumerate().take(6) {
            println!(
                "    layer {i}: {:?} {}x{} paintOrder={} page={} matrix=[{:.3} {:.3} {:.3} {:.3} {:.1} {:.1}]",
                layer.storage,
                layer.width,
                layer.height,
                layer.paint_order,
                layer.page_index,
                layer.matrix[0],
                layer.matrix[1],
                layer.matrix[2],
                layer.matrix[3],
                layer.matrix[4],
                layer.matrix[5]
            );
        }
    }
    Ok(())
}

fn render(args: &[String]) -> Result<(), String> {
    let mut input = None;
    let mut page = 0u32;
    let mut scale = 1.0f64;
    let mut output = None;
    let mut tiled = 0u16;
    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "--page" => {
                page = args
                    .get(index + 1)
                    .ok_or("--page needs a value")?
                    .parse()
                    .map_err(|e| format!("--page: {e}"))?;
                index += 2;
            }
            "--scale" => {
                scale = args
                    .get(index + 1)
                    .ok_or("--scale needs a value")?
                    .parse()
                    .map_err(|e| format!("--scale: {e}"))?;
                index += 2;
            }
            "--tiled" => {
                tiled = args
                    .get(index + 1)
                    .ok_or("--tiled needs a tile size")?
                    .parse()
                    .map_err(|e| format!("--tiled: {e}"))?;
                index += 2;
            }
            "--out" => {
                output = Some(args.get(index + 1).ok_or("--out needs a value")?.clone());
                index += 2;
            }
            other if other.starts_with("--") => return Err(format!("unknown flag {other:?}")),
            other => {
                input = Some(other.to_string());
                index += 1;
            }
        }
    }
    let input = input.ok_or("render needs an input file")?;
    let bytes = std::fs::read(&input).map_err(|e| format!("{input}: {e}"))?;
    let file = HepFile::parse(&bytes).map_err(|e| format!("{input}: {e}"))?;
    let scene = DecodedScene::load(&file).map_err(|e| format!("{input}: {e}"))?;
    let rect =
        page_rect(&scene, page).ok_or_else(|| format!("{input}: page {page} has no rect"))?;
    let started = std::time::Instant::now();
    let options = RenderOptions {
        scale,
        white_background: true,
    };
    let pixmap = if tiled > 0 {
        kitab_render_cpu::render_page_tiled(&scene, page, &options, tiled)
    } else {
        render_page(&scene, page, &options)
    }
    .map_err(|e| format!("{input}: {e}"))?;
    let elapsed = started.elapsed();
    let (width, height) = (pixmap.width(), pixmap.height());
    match output {
        Some(path) => {
            let png = kitab_render_cpu::to_png(pixmap).map_err(|e| format!("png: {e}"))?;
            std::fs::write(&path, &png).map_err(|e| format!("{path}: {e}"))?;
            println!(
                "{path}: {width}x{height} page={page} scale={scale} in {elapsed:?} ({} bytes)",
                png.len()
            );
        }
        None => println!(
            "{input}: {width}x{height} page={page} scale={scale} in {elapsed:?} rect={rect:?}"
        ),
    }
    Ok(())
}

fn render_pdf(args: &[String]) -> Result<(), String> {
    let mut input = None;
    let mut page = 0usize;
    let mut scale = 1.0f64;
    let mut output = None;
    let mut items_debug = false;
    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "--items" => {
                items_debug = true;
                index += 1;
            }
            "--page" => {
                page = args
                    .get(index + 1)
                    .and_then(|value| value.parse().ok())
                    .ok_or("--page needs a number")?;
                index += 2;
            }
            "--scale" => {
                scale = args
                    .get(index + 1)
                    .and_then(|value| value.parse().ok())
                    .ok_or("--scale needs a number")?;
                index += 2;
            }
            "--out" => {
                output = Some(args.get(index + 1).ok_or("--out needs a path")?.clone());
                index += 2;
            }
            value if !value.starts_with("--") => {
                input = Some(value.to_string());
                index += 1;
            }
            other => return Err(format!("unknown argument {other}")),
        }
    }
    let input = input.ok_or("render-pdf needs a PDF path")?;
    let bytes = std::fs::read(&input).map_err(|error| format!("{input}: {error}"))?;
    let pdf = kitab_pdf_scene::hayro_syntax::Pdf::new(bytes)
        .map_err(|error| format!("{input}: {error:?}"))?;
    let started = std::time::Instant::now();
    let (scene, skipped) = kitab_pdf_scene::device::compile_page(&pdf, page)
        .map_err(|error| format!("{input}: {error}"))?;
    let compiled = started.elapsed();
    if items_debug {
        for (index, item) in scene.items.iter().enumerate().take(40) {
            match item {
                kitab_pdf_scene::Item::Image {
                    width,
                    height,
                    rgba,
                    matrix,
                } => {
                    let dark = rgba.chunks_exact(4).filter(|pixel| pixel[0] < 128).count();
                    let alpha_zero = rgba.chunks_exact(4).filter(|pixel| pixel[3] == 0).count();
                    println!(
                        "  [{index}] image {width}x{height} {} bytes dark={dark} alpha0={alpha_zero} matrix={matrix:?}",
                        rgba.len()
                    );
                }
                other => println!("  [{index}] {other:?}"),
            }
        }
        println!(
            "  ... {} items total, {} skipped",
            scene.items.len(),
            skipped
        );
    }
    let render_started = std::time::Instant::now();
    let pixmap = kitab_render_cpu::native::render_scene(
        &scene,
        &kitab_render_cpu::native::SceneOptions {
            scale,
            white_background: true,
        },
    );
    let rendered = render_started.elapsed();
    let (width, height) = (pixmap.width(), pixmap.height());
    match output {
        Some(path) => {
            let png = kitab_render_cpu::to_png(pixmap).map_err(|error| format!("png: {error}"))?;
            std::fs::write(&path, &png).map_err(|error| format!("{path}: {error}"))?;
            println!(
                "{path}: {width}x{height} page={page} scale={scale} items={} skipped={skipped} compile={compiled:?} render={rendered:?} ({} bytes)",
                scene.items.len(),
                png.len()
            );
        }
        None => println!(
            "{input}: {width}x{height} page={page} items={} skipped={skipped} compile={compiled:?} render={rendered:?}",
            scene.items.len()
        ),
    }
    Ok(())
}
/// Render a page twice — through `hayro`'s own rasterizer and through the scene compiler —
/// and report how far apart the two agree.
fn compare_pdf(args: &[String]) -> Result<(), String> {
    let mut input = None;
    let mut page = 0usize;
    let mut scale = 1.0f64;
    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "--page" => {
                page = args
                    .get(index + 1)
                    .and_then(|value| value.parse().ok())
                    .ok_or("--page needs a number")?;
                index += 2;
            }
            "--scale" => {
                scale = args
                    .get(index + 1)
                    .and_then(|value| value.parse().ok())
                    .ok_or("--scale needs a number")?;
                index += 2;
            }
            value if !value.starts_with("--") => {
                input = Some(value.to_string());
                index += 1;
            }
            other => return Err(format!("unknown argument {other}")),
        }
    }
    let input = input.ok_or("compare-pdf needs a PDF path")?;
    let bytes = std::fs::read(&input).map_err(|error| format!("{input}: {error}"))?;
    let pdf = kitab_pdf_scene::hayro_syntax::Pdf::new(bytes)
        .map_err(|error| format!("{input}: {error:?}"))?;

    // Reference: hayro's own CPU rasterizer.
    let cache = hayro::RenderCache::new();
    let settings = hayro::RenderSettings::default();
    let pixmap_settings = hayro::PixmapSettings {
        x_scale: scale as f32,
        y_scale: scale as f32,
        bg_color: hayro::vello_cpu::peniko::Color::WHITE,
    };
    let page_ref = pdf
        .pages()
        .get(page)
        .ok_or_else(|| format!("{input}: page {page} is out of range"))?;
    let reference = hayro::render(
        page_ref,
        &cache,
        &hayro::hayro_interpret::InterpreterSettings::default(),
        &settings,
        &pixmap_settings,
    );

    let (scene, skipped) = kitab_pdf_scene::device::compile_page(&pdf, page)
        .map_err(|error| format!("{input}: {error}"))?;
    let ours = kitab_render_cpu::native::render_scene(
        &scene,
        &kitab_render_cpu::native::SceneOptions {
            scale,
            white_background: true,
        },
    );

    let (width, height) = (
        reference.width().min(ours.width()),
        reference.height().min(ours.height()),
    );
    let reference_data = reference.data_as_u8_slice();
    let our_data = ours.data_as_u8_slice();
    let reference_stride = usize::from(reference.width()) * 4;
    let our_stride = usize::from(ours.width()) * 4;
    let (mut sum, mut over_8, mut over_32, mut total) = (0u64, 0u64, 0u64, 0u64);
    for row in 0..usize::from(height) {
        for column in 0..usize::from(width) {
            let a = row * reference_stride + column * 4;
            let b = row * our_stride + column * 4;
            let mut pixel_max = 0i32;
            for channel in 0..3 {
                let difference =
                    i32::from(reference_data[a + channel]) - i32::from(our_data[b + channel]);
                pixel_max = pixel_max.max(difference.abs());
                sum += difference.unsigned_abs() as u64;
            }
            if pixel_max > 8 {
                over_8 += 1;
            }
            if pixel_max > 32 {
                over_32 += 1;
            }
            total += 1;
        }
    }
    let mean = sum as f64 / (total.max(1) * 3) as f64;
    let pct_8 = 100.0 * over_8 as f64 / total.max(1) as f64;
    let pct_32 = 100.0 * over_32 as f64 / total.max(1) as f64;
    println!(
        "{input} page={page} scale={scale} {width}x{height} items={} skipped={skipped} mean_abs={mean:.3} over8={pct_8:.2}% over32={pct_32:.2}%",
        scene.items.len()
    );
    Ok(())
}
