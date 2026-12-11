//! Run in separate processes with KITAB_PDF_AREA_LEGACY=1, or
//! KITAB_PDF_BITMAP_THREADS=1/4. No environment mutation in this executable.
//! Reports end-to-end area_scene (one image), including allocation, not rasterization.
use kitab_pdf_scene::{Item, PageScene};
use std::hint::black_box;
use std::time::Instant;

fn main() {
    let rounds = std::env::args()
        .nth(1)
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(11)
        .clamp(3, 101);
    let legacy = std::env::var("KITAB_PDF_AREA_LEGACY").is_ok_and(|s| s == "1");
    let threads = std::env::var("KITAB_PDF_BITMAP_THREADS")
        .ok()
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(0);
    // Boundary sources, skinny sources, and fixed source work with changing row parallelism.
    let mut cases = vec![
        (32, 33, 0.5),
        (128, 129, 0.5),
        (511, 513, 0.5),
        (512, 512, 0.5),
        (1024, 128, 0.5),
        (2048, 129, 0.5),
        (2048, 2048, 0.35),
        (4096, 4096, 0.35),
    ];
    for rows in [1, 2, 4, 8, 16, 32, 128] {
        cases.push((2048, 2048, f64::from(rows) / 2048.0));
    }
    println!(
        "{{\"legacy\":{legacy},\"threads_requested\":{threads},\"rounds\":{rounds},\"cases\":["
    );
    for (index, (width, height, scale)) in cases.into_iter().enumerate() {
        let mut state = 0x6a09_e667_f3bc_c909_u64;
        let rgba: Vec<_> = (0..width as usize * height as usize * 4)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                state as u8
            })
            .collect();
        let page = PageScene {
            width: width as f32,
            height: height as f32,
            items: vec![Item::Image {
                width,
                height,
                rgba,
                matrix: [1., 0., 0., 1., 0., 0.],
            }],
        };
        black_box(kitab_pdf_scene::sampling::area_scene(&page, scale));
        let mut times = Vec::with_capacity(rounds);
        let mut expected = None;
        let mut out_w = 0;
        let mut out_h = 0;
        for _ in 0..rounds {
            let start = Instant::now();
            let output = black_box(kitab_pdf_scene::sampling::area_scene(
                black_box(&page),
                scale,
            ));
            times.push(start.elapsed().as_secs_f64() * 1000.);
            let Item::Image {
                width,
                height,
                rgba,
                ..
            } = &output.items[0]
            else {
                unreachable!()
            };
            out_w = *width;
            out_h = *height;
            let hash = rgba.iter().fold(0xcbf2_9ce4_8422_2325_u64, |hash, byte| {
                (hash ^ u64::from(*byte)).wrapping_mul(0x100_0000_01b3)
            });
            if let Some(previous) = expected {
                assert_eq!(hash, previous);
            }
            expected = Some(hash);
        }
        times.sort_by(f64::total_cmp);
        println!(
            "{}{{\"source\":[{width},{height}],\"target\":[{out_w},{out_h}],\"scale\":{scale:.10},\"median_ms\":{:.6},\"min_ms\":{:.6},\"hash\":\"{:016x}\"}}",
            if index == 0 { "" } else { "," },
            times[rounds / 2],
            times[0],
            expected.unwrap()
        );
    }
    println!("]}}");
}
