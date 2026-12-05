//! The GPU path's two self-tests, both of which end in a real GPUI window whose
//! own pixels are read back with `PrintWindow`:
//!
//! * **G1** (decisions D17/D18) — a Direct3D 12 texture, shared by NT handle,
//!   drawn by GPUI's Direct3D 11 renderer as a quad covering the window. It is
//!   cleared green, so the window is green only if the whole chain holds.
//! * **G2** (this crate + `kitab-render-gpu`) — a real PDF page drawn on the GPU
//!   by vello into the same kind of shared texture, then shown in the window.
//!   The window's pixels are compared against the texture's own pixels.
//!
//! ```text
//! D3D12 texture (SHARED | ALLOW_SIMULTANEOUS_ACCESS)   shared.rs / kitab-render-gpu
//!   -> CreateSharedHandle                             (a u64 NT handle)
//!   -> RenderImage::kitab_from_shared_texture          gpui patch
//!   -> D3D11 OpenSharedResource1 + SRV                 directx_atlas.rs
//!   -> polychrome sprite drawn over the window         directx_renderer.rs
//!   -> present; PrintWindow reads the window back      capture.rs
//! ```
//!
//! Nothing in between copies the pixels to RAM, which is the point of the whole
//! GPU design: the page texture is sampled where the GPU wrote it.
//!
//! Run:
//! `cargo run --release -p kitab-gpu-selftest [-- --size 512] [-- --out shot.png]`
//! `cargo run --release -p kitab-gpu-selftest -- --pdf page.pdf [--page 0] [--scale 1] [--out shot.png]`
//! Exit code 0: the window's own pixels matched the expectation.

#[cfg(not(windows))]
fn main() {
    eprintln!("kitab-gpu-selftest is Windows only (shared Direct3D textures)");
    std::process::exit(2);
}

#[cfg(windows)]
mod capture;
#[cfg(windows)]
mod shared;

#[cfg(windows)]
fn main() {
    if let Err(error) = run() {
        eprintln!("FAIL: {error}");
        std::process::exit(1);
    }
}

#[cfg(windows)]
struct Arguments {
    size_px: u32,
    pdf: Option<std::path::PathBuf>,
    page: usize,
    scale: f64,
    repeat: usize,
    timing_only: bool,
    output: Option<std::path::PathBuf>,
}

#[cfg(windows)]
fn parse_arguments() -> Arguments {
    let mut arguments = Arguments {
        size_px: 512,
        pdf: None,
        page: 0,
        scale: 1.0,
        repeat: 5,
        timing_only: false,
        output: None,
    };
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--size" => arguments.size_px = args.next().and_then(|v| v.parse().ok()).unwrap_or(512),
            "--pdf" => arguments.pdf = args.next().map(std::path::PathBuf::from),
            "--page" => arguments.page = args.next().and_then(|v| v.parse().ok()).unwrap_or(0),
            "--scale" => arguments.scale = args.next().and_then(|v| v.parse().ok()).unwrap_or(1.0),
            "--repeat" => arguments.repeat = args.next().and_then(|v| v.parse().ok()).unwrap_or(5),
            "--timing-only" => arguments.timing_only = true,
            "--out" => arguments.output = args.next().map(std::path::PathBuf::from),
            other => eprintln!("ignoring unknown argument {other}"),
        }
    }
    arguments
}

#[cfg(windows)]
fn run() -> Result<(), Box<dyn std::error::Error>> {
    let arguments = parse_arguments();
    match arguments.pdf {
        Some(path) => run_page(
            &path,
            arguments.page,
            arguments.scale,
            arguments.repeat,
            arguments.timing_only,
            arguments.output,
        ),
        None => run_green(arguments.size_px, arguments.output),
    }
}

/// G1: clear a shared texture green and show it. Green in the window means the
/// Direct3D 12 texture reached the Direct3D 11 renderer without a RAM copy.
#[cfg(windows)]
fn run_green(
    size_px: u32,
    output: Option<std::path::PathBuf>,
) -> Result<(), Box<dyn std::error::Error>> {
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use gpui::{Bounds, DevicePixels, point, px, size};

    use crate::shared::{SharedTexture, is_green, pixel_at};

    // 1. The producer: a Direct3D 12 texture shared by NT handle, cleared green.
    let texture = SharedTexture::new_green(size_px, size_px)?;
    let (width, height) = texture.size();
    let written = texture.read_back()?;
    let center = pixel_at(&written, width, width / 2, height / 2);
    println!(
        "d3d12 shared texture {width}x{height} handle=0x{:x} cleared through d3d11 -> center {:?}",
        texture.handle(),
        center
    );
    if !is_green(center) {
        return Err(format!("the shared texture did not take the green clear: {center:?}").into());
    }

    // 2. A GPUI image made of that texture. It never sees the bytes above.
    let image = Arc::new(gpui::RenderImage::kitab_from_shared_texture(
        texture.handle(),
        size(DevicePixels(width as i32), DevicePixels(height as i32)),
    ));

    // The producer must outlive every view GPUI opens, so it lives for the process.
    let _texture = Box::leak(Box::new(texture));

    // 3. The window: one canvas painting the image over its whole client area.
    let bounds = Bounds {
        origin: point(px(140.0), px(140.0)),
        size: size(px(620.0), px(620.0)),
    };
    std::thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(20);
        let mut attempt = 0;
        let mut last = String::from("no window yet");
        while Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(250));
            attempt += 1;
            let Some(window) = capture::find_window() else {
                continue;
            };
            let Some(shot) = capture::capture(window) else {
                last = "capture failed".into();
                continue;
            };
            let fraction = shot.green_fraction();
            let middle = shot.pixel(shot.width / 2, shot.height / 2);
            last = format!(
                "{}x{} via {}, {:.1}% green, center {:?}",
                shot.width,
                shot.height,
                shot.method,
                fraction * 100.0,
                middle
            );
            if attempt % 4 == 0 || fraction > 0.9 {
                println!("attempt {attempt}: {last}");
            }
            if fraction > 0.9 && is_green(middle) {
                if let Some(path) = &output {
                    if let Some(parent) = path.parent() {
                        let _ = std::fs::create_dir_all(parent);
                    }
                    let mut rgba = shot.bgra.clone();
                    for pixel in rgba.chunks_exact_mut(4) {
                        pixel.swap(0, 2);
                    }
                    match image::save_buffer(
                        path,
                        &rgba,
                        shot.width,
                        shot.height,
                        image::ColorType::Rgba8,
                    ) {
                        Ok(()) => println!("wrote {}", path.display()),
                        Err(error) => println!("could not write {}: {error}", path.display()),
                    }
                }
                println!("PASS (G1): the window shows the Direct3D 12 shared texture ({last})");
                std::process::exit(0);
            }
        }
        println!("FAIL: the window never showed the shared texture green ({last})");
        std::process::exit(1);
    });

    open_window(bounds, "kitab-gpu-selftest (G1)", image);
    Ok(())
}

/// G2: draw a real page with `kitab-render-gpu` and show it. The window's own
/// pixels are compared against the texture's pixels, so this asserts the page
/// reached the screen through the shared texture and nothing else.
#[cfg(windows)]
fn run_page(
    path: &std::path::Path,
    page_index: usize,
    scale: f64,
    repeat: usize,
    timing_only: bool,
    output: Option<std::path::PathBuf>,
) -> Result<(), Box<dyn std::error::Error>> {
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use gpui::{Bounds, DevicePixels, point, px, size};
    use kitab_pdf_scene::{device::compile_page, hayro_syntax::Pdf};

    // 1. Compile the page exactly as the app would.
    let bytes = std::fs::read(path)?;
    let pdf = Pdf::new(bytes).map_err(|error| format!("{path:?}: {error:?}"))?;
    let (scene, skipped) =
        compile_page(&pdf, page_index).map_err(|error| format!("{path:?}: {error:?}"))?;
    println!(
        "{} page {page_index}: {} items, {skipped} skipped",
        path.display(),
        scene.items.len()
    );

    // 2. The GPU draws it into a shared texture and hands over the NT handle.
    let opened = Instant::now();
    let mut renderer = kitab_render_gpu::GpuRenderer::new()?;
    let open = opened.elapsed();
    println!(
        "gpu {} opened in {:.2} ms (device + pipelines)",
        renderer.adapter().name,
        open.as_secs_f64() * 1000.0
    );
    let started = Instant::now();
    let page = renderer.render_page(&scene, scale)?;
    let first = started.elapsed();
    println!(
        "gpu {}: first render {}x{} in {:.2} ms (pipelines warm up here), handle=0x{:x}",
        renderer.adapter().name,
        page.width,
        page.height,
        first.as_secs_f64() * 1000.0,
        page.handle
    );
    // Steady state: what a page costs once the pipelines and buffers exist.
    let pixels = u64::from(page.width) * u64::from(page.height);
    let mut times = Vec::new();
    for _ in 1..repeat.max(1) {
        let started = Instant::now();
        let _ = renderer.render_page(&scene, scale)?;
        times.push(started.elapsed().as_secs_f64() * 1000.0);
    }
    if !times.is_empty() {
        let mut sorted = times.clone();
        sorted.sort_by(|a, b| a.partial_cmp(b).unwrap());
        println!(
            "  {} more renders: median {:.2} ms, min {:.2} ms, {:.1} Mpix -> {:.2} ms/Mpix",
            times.len(),
            sorted[sorted.len() / 2],
            sorted[0],
            pixels as f64 / 1e6,
            sorted[sorted.len() / 2] / (pixels as f64 / 1e6)
        );
    }
    if timing_only {
        std::process::exit(0);
    }
    let expected = renderer.read_pixels(&page)?;
    // Verification only; the window never reads these bytes.
    drop(pdf);

    let image = Arc::new(gpui::RenderImage::kitab_from_shared_texture(
        page.handle,
        size(
            DevicePixels(page.width as i32),
            DevicePixels(page.height as i32),
        ),
    ));
    let (width, height) = (page.width, page.height);

    // The renderer owns the texture, so it outlives the window.
    let _renderer = Box::leak(Box::new(renderer));

    // 3. Show it: the client area is the page at 1:1 on a 1.5 device scale.
    let bounds = Bounds {
        origin: point(px(90.0), px(60.0)),
        size: size(px(width as f32 / 1.5), px(height as f32 / 1.5)),
    };
    std::thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(20);
        let mut last = String::from("no window yet");
        while Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(250));
            let Some(window) = capture::find_window() else {
                continue;
            };
            let Some(shot) = capture::capture(window) else {
                last = "capture failed".into();
                continue;
            };
            last = format!("{}x{} via {}", shot.width, shot.height, shot.method);

            let mut rgba = shot.bgra.clone();
            for pixel in rgba.chunks_exact_mut(4) {
                pixel.swap(0, 2);
            }
            let Some(shot_image) = image::RgbaImage::from_raw(shot.width, shot.height, rgba) else {
                continue;
            };
            // The window may be a pixel off the texture size at some DPI.
            let resized = if (shot.width, shot.height) == (width, height) {
                shot_image
            } else {
                image::imageops::resize(
                    &shot_image,
                    width,
                    height,
                    image::imageops::FilterType::Triangle,
                )
            };

            let mut sum = 0u64;
            let mut count = 0u64;
            for (window_pixel, texture_pixel) in resized.pixels().zip(expected.chunks_exact(4)) {
                for channel in 0..3 {
                    sum += u64::from(window_pixel.0[channel].abs_diff(texture_pixel[channel]));
                    count += 1;
                }
            }
            let mean = sum as f64 / count.max(1) as f64;
            let worst = resized
                .pixels()
                .zip(expected.chunks_exact(4))
                .map(|(a, b)| (0..3).map(|c| a.0[c].abs_diff(b[c])).max().unwrap_or(0))
                .max()
                .unwrap_or(0);

            // Report the best of a ±2 pixel alignment sweep: gpui rounds the
            // sprite's logical bounds to device pixels, so the page can land a
            // pixel off and that is not a texture-sharing failure.
            let mut best = (mean, 0i32, 0i32);
            for dy in -2i32..=2 {
                for dx in -2i32..=2 {
                    if dx == 0 && dy == 0 {
                        continue;
                    }
                    let mut shifted_sum = 0u64;
                    let mut shifted_count = 0u64;
                    for y in 0..height {
                        for x in 0..width {
                            let Some(sx) = x.checked_add_signed(dx) else {
                                continue;
                            };
                            let Some(sy) = y.checked_add_signed(dy) else {
                                continue;
                            };
                            if sx >= width || sy >= height {
                                continue;
                            }
                            let window_pixel = resized.get_pixel(sx, sy).0;
                            let texture_pixel = &expected[((y * width + x) * 4) as usize..][..4];
                            for channel in 0..3 {
                                shifted_sum += u64::from(
                                    window_pixel[channel].abs_diff(texture_pixel[channel]),
                                );
                                shifted_count += 1;
                            }
                        }
                    }
                    let shifted_mean = shifted_sum as f64 / shifted_count.max(1) as f64;
                    if shifted_mean < best.0 {
                        best = (shifted_mean, dx, dy);
                    }
                }
            }
            last = format!(
                "{last}, mean|window - texture|={mean:.2}, max={worst}, best shift ({},{}) -> {:.2}",
                best.1, best.2, best.0
            );
            // Keep the last capture on disk, so a failing run can be looked at.
            let _ = resized.save("target/g2-window-last.png");
            if mean < 6.0 || best.0 < 6.0 {
                if let Some(path) = &output {
                    if let Some(parent) = path.parent() {
                        let _ = std::fs::create_dir_all(parent);
                    }
                    match resized.save(path) {
                        Ok(()) => println!("wrote {}", path.display()),
                        Err(error) => println!("could not write {}: {error}", path.display()),
                    }
                }
                println!("PASS (G2): the window shows the GPU-rendered page ({last})");
                std::process::exit(0);
            }
        }
        println!("FAIL: the window never showed the GPU page ({last})");
        std::process::exit(1);
    });

    open_window(bounds, "kitab-gpu-selftest (G2)", image);
    Ok(())
}

/// Open one window whose whole client area is `image`.
#[cfg(windows)]
fn open_window(
    bounds: gpui::Bounds<gpui::Pixels>,
    title: &'static str,
    image: std::sync::Arc<gpui::RenderImage>,
) {
    use gpui::{
        App, AppContext, Application, Context, Corners, IntoElement, Render, Styled, Window,
        WindowBounds, WindowOptions, canvas,
    };

    struct GpuView {
        image: std::sync::Arc<gpui::RenderImage>,
    }

    impl Render for GpuView {
        fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
            let image = self.image.clone();
            canvas(
                |_, _, _| (),
                move |bounds, _, window, _| {
                    if let Err(error) =
                        window.paint_image(bounds, Corners::default(), image.clone(), 0, false)
                    {
                        eprintln!("paint_image failed: {error:#}");
                    }
                },
            )
            .size_full()
        }
    }

    let app = Application::new();
    app.run(move |cx: &mut App| {
        let opened = cx.open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                titlebar: Some(gpui::TitlebarOptions {
                    title: Some(title.into()),
                    ..Default::default()
                }),
                focus: true,
                show: true,
                ..Default::default()
            },
            move |_window, cx| {
                cx.new(|_cx| GpuView {
                    image: image.clone(),
                })
            },
        );
        if let Err(error) = opened {
            eprintln!("FAIL: could not open the window: {error}");
            std::process::exit(1);
        }
        cx.activate(true);
    });
}

/// The green clear value, for reference in logs.
#[cfg(windows)]
#[allow(dead_code)]
const CLEARED_TO: [f32; 4] = shared::GREEN;
