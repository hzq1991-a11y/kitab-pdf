//! Regression probe for GPUI's external shared-texture atlas budget.
//!
//! Run from the workspace with the budget supplied by the caller:
//! `KITAB_PDF_ATLAS_BUDGET_MB=1 cargo run --release -p kitab-gpu-selftest --bin atlas_budget --offline`
//!
//! Three 512² shared textures are painted in one frame.  They are each one MiB,
//! so a correct atlas must keep all three while that frame references them even
//! though the configured budget is one MiB.  The next frame references only the
//! last texture and must trim the other two.  The process exits from the capture
//! thread after the two assertions (or a bounded timeout).

#[cfg(not(windows))]
fn main() {
    eprintln!("atlas_budget is Windows-only");
    std::process::exit(2);
}

#[cfg(windows)]
#[path = "../capture.rs"]
mod capture;
#[cfg(windows)]
#[path = "../shared.rs"]
mod shared;

#[cfg(windows)]
fn main() {
    if let Err(error) = run() {
        eprintln!("FAIL: {error}");
        std::process::exit(1);
    }
}

#[cfg(windows)]
fn run() -> Result<(), Box<dyn std::error::Error>> {
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    const BUDGET_BYTES: u64 = 1_048_576;
    const TEXTURE_BYTES: u64 = 512 * 512 * 4;

    println!(
        "atlas budget probe: starting (three 512x512 textures, external budget must be 1 MiB)"
    );
    // PrintWindow can block in the native API; a separate watchdog bounds the
    // entire probe even if the capture thread cannot make progress.
    std::thread::spawn(|| {
        std::thread::sleep(std::time::Duration::from_secs(10));
        eprintln!("FAIL atlas budget probe exceeded its 10-second watchdog");
        std::process::exit(1);
    });
    if std::env::var("KITAB_PDF_ATLAS_BUDGET_MB").as_deref() != Ok("1") {
        return Err("set KITAB_PDF_ATLAS_BUDGET_MB=1 when invoking atlas_budget".into());
    }

    let phase = Arc::new(AtomicUsize::new(0));
    let textures = [
        shared::SharedTexture::new_green(512, 512)?,
        shared::SharedTexture::new_green(512, 512)?,
        shared::SharedTexture::new_green(512, 512)?,
    ];
    let images = [
        Arc::new(gpui::RenderImage::kitab_from_shared_texture(
            textures[0].handle(),
            gpui::size(gpui::DevicePixels(512), gpui::DevicePixels(512)),
        )),
        Arc::new(gpui::RenderImage::kitab_from_shared_texture(
            textures[1].handle(),
            gpui::size(gpui::DevicePixels(512), gpui::DevicePixels(512)),
        )),
        Arc::new(gpui::RenderImage::kitab_from_shared_texture(
            textures[2].handle(),
            gpui::size(gpui::DevicePixels(512), gpui::DevicePixels(512)),
        )),
    ];

    // Match the existing G1 probe: producers outlive every imported GPUI view.
    // The test exits the process after capture, so no teardown order is involved.
    let _producers = Box::leak(Box::new(textures));
    let monitor_phase = phase.clone();
    std::thread::spawn(move || {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(9);
        let mut window = None;
        let mut phase_one = false;
        let mut last = String::from("no window yet");
        while std::time::Instant::now() < deadline {
            if window.is_none() {
                window = capture::find_window();
            }
            if let Some(hwnd) = window {
                if let Some(shot) = capture::capture(hwnd) {
                    let centers = [
                        shot.pixel(shot.width / 6, shot.height / 2),
                        shot.pixel(shot.width / 2, shot.height / 2),
                        shot.pixel(shot.width.saturating_mul(5) / 6, shot.height / 2),
                    ];
                    let green = centers.map(shared::is_green);
                    let (external_count, external_bytes) = gpui::kitab_atlas_usage();
                    last = format!(
                        "{}x{} via {}, centers={green:?}, atlas={external_count} textures/{external_bytes} bytes",
                        shot.width, shot.height, shot.method
                    );
                    if !phase_one && green == [true, true, true] {
                        if external_count < 3 || external_bytes < TEXTURE_BYTES * 3 {
                            eprintln!(
                                "FAIL phase 0: {last}; all visible textures must remain pinned"
                            );
                            std::process::exit(1);
                        }
                        println!("phase 0 PASS: {last}");
                        phase_one = true;
                        monitor_phase.store(1, Ordering::Release);
                    } else if phase_one
                        && green[2]
                        && !green[0]
                        && !green[1]
                        && external_count <= 1
                        && external_bytes <= BUDGET_BYTES
                    {
                        println!("phase 1 PASS: {last}");
                        std::process::exit(0);
                    }
                }
            }
            std::thread::sleep(std::time::Duration::from_millis(60));
        }
        eprintln!("FAIL atlas budget probe timed out: {last}");
        std::process::exit(1);
    });

    open_window(images, phase);
    Ok(())
}

#[cfg(windows)]
fn open_window(
    images: [std::sync::Arc<gpui::RenderImage>; 3],
    phase: std::sync::Arc<std::sync::atomic::AtomicUsize>,
) {
    use gpui::{
        App, AppContext, Application, Bounds, Context, Corners, IntoElement, Render, Styled,
        Window, WindowBounds, WindowOptions, canvas, point, px, size,
    };

    struct AtlasView {
        images: [std::sync::Arc<gpui::RenderImage>; 3],
        phase: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    }

    impl Render for AtlasView {
        fn render(&mut self, window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
            let images = self.images.clone();
            let phase = self.phase.load(std::sync::atomic::Ordering::Acquire);
            // The monitor changes `phase` from another thread.  A recurring frame
            // is the smallest self-contained way to make that change visible
            // without adding an application-specific control or modifying GPUI.
            window.request_animation_frame();
            canvas(
                |_, _, _| (),
                move |bounds, _, window, _| {
                    let stripe_width = f32::from(bounds.size.width) / 3.0;
                    let image_indices: &[usize] = if phase == 0 { &[0, 1, 2] } else { &[2] };
                    for &index in image_indices {
                        let image_bounds = Bounds {
                            origin: point(
                                bounds.origin.x + px(stripe_width * index as f32),
                                bounds.origin.y,
                            ),
                            size: size(px(stripe_width), bounds.size.height),
                        };
                        if let Err(error) = window.paint_image(
                            image_bounds,
                            Corners::default(),
                            images[index].clone(),
                            0,
                            false,
                        ) {
                            eprintln!("paint_image failed for stripe {index}: {error:#}");
                        }
                    }
                },
            )
            .size_full()
        }
    }

    let app = Application::new();
    app.run(move |cx: &mut App| {
        let bounds = Bounds {
            origin: point(px(100.0), px(100.0)),
            size: size(px(1200.0), px(420.0)),
        };
        let opened = cx.open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                titlebar: Some(gpui::TitlebarOptions {
                    title: Some("kitab-gpu-selftest (atlas budget)".into()),
                    ..Default::default()
                }),
                focus: true,
                show: true,
                ..Default::default()
            },
            move |_window, cx| {
                cx.new(|_cx| AtlasView {
                    images: images.clone(),
                    phase: phase.clone(),
                })
            },
        );
        if let Err(error) = opened {
            eprintln!("FAIL: could not open atlas probe window: {error}");
            std::process::exit(1);
        }
        cx.activate(true);
    });
}
