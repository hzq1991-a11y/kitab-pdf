//! Small, dependency-free benchmark for pixel post-processing.
//!
//! Run from the workspace with an optimized example build, for example:
//! `cargo run -p kitab-render-cpu --release --example pixel_bench -- --report pixel-report.txt`
//! The benchmark intentionally resets each input before starting the timer.  The reset
//! allocation/copy is therefore not part of any reported operation time.

use std::hint::black_box;
use std::time::{Duration, Instant};

use kitab_render_cpu::pixels::{premultiply_rgba, swap_red_blue, text_contrast};

const REPEATS: usize = 7;
const INK: f32 = 0.1;
const GAMMA: f32 = 0.7;
const GAIN: f32 = 1.25;

fn main() {
    let report_path = report_path();
    let backend = simd_backend();
    let mut report = String::new();
    push_line(&mut report, format!("pixel backend: {backend}"));
    push_line(
        &mut report,
        "all timings are median of 7 runs; input reset is outside the timer".to_owned(),
    );

    for megapixels in [2usize, 24] {
        let pixel_count = megapixels * 1_000_000;
        let rgba = make_rgba(pixel_count);
        let gray_bgra = make_gray_bgra(pixel_count);

        let (old_premultiply, new_premultiply) = compare(&rgba, old_premultiply, premultiply_rgba);
        let (old_swap, new_swap) = compare(&rgba, old_swap_red_blue, swap_red_blue);
        let (old_contrast, new_contrast) = compare(&gray_bgra, old_text_contrast, |buffer| {
            text_contrast(buffer, INK, GAMMA, GAIN)
        });

        let size = format!("{megapixels} MP ({} bytes)", pixel_count * 4);
        push_line(
            &mut report,
            format_result(&size, "premultiply", old_premultiply, new_premultiply),
        );
        push_line(
            &mut report,
            format_result(&size, "swap", old_swap, new_swap),
        );
        push_line(
            &mut report,
            format_result(&size, "contrast", old_contrast, new_contrast),
        );
    }

    if let Some(path) = report_path {
        std::fs::write(&path, report.as_bytes())
            .unwrap_or_else(|error| panic!("cannot write UTF-8 report {path}: {error}"));
        println!("report: {path}");
    }
}

/// Measure old and new implementations over identical reset inputs.
///
/// Both buffers are reused; reset copies and full-buffer equality checks are outside
/// the timer. Alternating the execution order reduces systematic first/second bias.
fn compare<F, G>(source: &[u8], mut old: F, mut new: G) -> (Duration, Duration)
where
    F: FnMut(&mut [u8]),
    G: FnMut(&mut [u8]),
{
    let mut old_output = source.to_vec();
    let mut new_output = source.to_vec();
    // Untimed warm-up includes CPU feature detection and verifies the entire output.
    old(black_box(old_output.as_mut_slice()));
    new(black_box(new_output.as_mut_slice()));
    assert_eq!(old_output, new_output, "old and new pixel outputs differ");

    let mut old_times = [Duration::ZERO; REPEATS];
    let mut new_times = [Duration::ZERO; REPEATS];
    for repeat in 0..REPEATS {
        if repeat % 2 == 0 {
            old_times[repeat] = measure(source, &mut old_output, &mut old);
            new_times[repeat] = measure(source, &mut new_output, &mut new);
        } else {
            new_times[repeat] = measure(source, &mut new_output, &mut new);
            old_times[repeat] = measure(source, &mut old_output, &mut old);
        }
        assert_eq!(old_output, new_output, "old and new pixel outputs differ");
    }
    old_times.sort_unstable();
    new_times.sort_unstable();
    (old_times[REPEATS / 2], new_times[REPEATS / 2])
}

fn measure<F>(source: &[u8], buffer: &mut [u8], operation: &mut F) -> Duration
where
    F: FnMut(&mut [u8]),
{
    buffer.copy_from_slice(source);
    let started = Instant::now();
    operation(black_box(&mut *buffer));
    let elapsed = started.elapsed();
    black_box(buffer);
    elapsed
}

fn old_premultiply(rgba: &mut [u8]) {
    for pixel in rgba.chunks_exact_mut(4) {
        let alpha = u32::from(pixel[3]);
        for channel in &mut pixel[..3] {
            *channel = ((u32::from(*channel) * alpha + 127) / 255) as u8;
        }
    }
}

fn old_swap_red_blue(buffer: &mut [u8]) {
    for word in buffer.chunks_exact_mut(4) {
        let value = u32::from_ne_bytes([word[0], word[1], word[2], word[3]]);
        let swapped = (value & 0xFF00_FF00) | ((value >> 16) & 0xFF) | ((value & 0xFF) << 16);
        word.copy_from_slice(&swapped.to_ne_bytes());
    }
}

/// The pre-LUT scalar curve used by the engine's original text-contrast pass.
fn old_text_contrast(bgra: &mut [u8]) {
    let ink = INK.clamp(0.0, 0.98);
    let span = 1.0 - ink;
    for pixel in bgra.chunks_exact_mut(4) {
        let luma = (0.2126 * f32::from(pixel[2])
            + 0.7152 * f32::from(pixel[1])
            + 0.0722 * f32::from(pixel[0]))
            / 255.0;
        if luma >= 0.999 {
            continue;
        }
        let coverage = ((1.0 - luma) / span).clamp(0.0, 1.0);
        if coverage <= 0.002 {
            continue;
        }
        let darker = (coverage.powf(GAMMA) * GAIN).clamp(0.0, 1.0);
        let value = ((1.0 - darker * span) * 255.0).round().clamp(0.0, 255.0) as u8;
        pixel[0] = value;
        pixel[1] = value;
        pixel[2] = value;
    }
}

fn make_rgba(pixel_count: usize) -> Vec<u8> {
    let mut data = vec![0u8; pixel_count * 4];
    for (index, pixel) in data.chunks_exact_mut(4).enumerate() {
        let i = index as u32;
        pixel[0] = i.wrapping_mul(17).wrapping_add(11) as u8;
        pixel[1] = i.wrapping_mul(43).wrapping_add(73) as u8;
        pixel[2] = i.wrapping_mul(97).wrapping_add(151) as u8;
        pixel[3] = i.wrapping_mul(29).wrapping_add(19) as u8;
    }
    data
}

fn make_gray_bgra(pixel_count: usize) -> Vec<u8> {
    let mut data = vec![0u8; pixel_count * 4];
    for (index, pixel) in data.chunks_exact_mut(4).enumerate() {
        let gray = (index as u32).wrapping_mul(37).wrapping_add(23) as u8;
        pixel[0] = gray;
        pixel[1] = gray;
        pixel[2] = gray;
        pixel[3] = (index as u32).wrapping_mul(13).wrapping_add(7) as u8;
    }
    data
}

fn format_result(size: &str, operation: &str, old: Duration, new: Duration) -> String {
    let old_ms = old.as_secs_f64() * 1_000.0;
    let new_ms = new.as_secs_f64() * 1_000.0;
    format!(
        "{size} {operation}: old={old_ms:.3} ms new={new_ms:.3} ms speedup={:.2}x",
        old_ms / new_ms.max(f64::MIN_POSITIVE)
    )
}

fn push_line(report: &mut String, line: String) {
    println!("{line}");
    report.push_str(&line);
    report.push('\n');
}

fn report_path() -> Option<String> {
    let mut args = std::env::args().skip(1);
    while let Some(argument) = args.next() {
        if let Some(path) = argument.strip_prefix("--report=") {
            return Some(path.to_owned());
        }
        if argument == "--report" {
            return args.next();
        }
    }
    None
}

fn simd_backend() -> &'static str {
    #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
    {
        if std::is_x86_feature_detected!("avx2") {
            return "AVX2";
        }
        if std::is_x86_feature_detected!("sse2") {
            return "SSE2";
        }
    }
    "scalar"
}
