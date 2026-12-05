//! Capture another process's window to a PNG, using the same
//! `PrintWindow(PW_CLIENTONLY | PW_RENDERFULLCONTENT)` path the self-tests use.
//!
//! ```text
//! window_shot <pid> <out.png> [--scroll <notches>] [--zoom <steps>] [--wait <ms>]
//! ```
//!
//! Exists because the release app is a GUI-subsystem binary: it has no console,
//! so a screenshot of its window is often the only evidence of what it drew.
//!
//! `--scroll` wheels the window and `--zoom` presses `ctrl-=`, the reader's
//! zoom-in binding. Both make the reader draw pages it has not drawn yet, which
//! is how a capture reaches a page the GPU produced: the pages that are already
//! on screen were drawn by the CPU while the renderer was still opening
//! (decisions D20).

use std::path::PathBuf;
use std::time::Duration;

#[path = "../capture.rs"]
mod capture;
#[path = "../shared.rs"]
mod shared;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut positional = Vec::new();
    let mut notches = 0i32;
    let mut zooms = 0i32;
    let mut resize: Option<(i32, i32)> = None;
    let mut click: Option<(i32, i32)> = None;
    let mut hover: Option<(i32, i32, u64)> = None;
    let mut wheel_zoom = false;
    let mut top = false;
    let mut scroll_ms: u64 = 60;
    let mut zoom_ms: u64 = 120;
    let mut wait = 900u64;
    let mut arguments = std::env::args().skip(1);
    while let Some(argument) = arguments.next() {
        match argument.as_str() {
            "--scroll-ms" => {
                scroll_ms = arguments
                    .next()
                    .ok_or("--scroll-ms needs a count")?
                    .parse()?;
            }
            "--scroll" => notches = arguments.next().ok_or("--scroll needs a count")?.parse()?,
            "--zoom" => zooms = arguments.next().ok_or("--zoom needs a count")?.parse()?,
            "--resize" => {
                let size = arguments.next().ok_or("--resize needs WxH")?;
                let (width, height) = size.split_once('x').ok_or("--resize needs WxH")?;
                resize = Some((width.parse()?, height.parse()?));
            }
            "--wait" => wait = arguments.next().ok_or("--wait needs ms")?.parse()?,
            "--zoom-ms" => {
                zoom_ms = arguments.next().ok_or("--zoom-ms needs ms")?.parse()?;
            }
            "--zoom-wheel" => {
                zooms = arguments
                    .next()
                    .ok_or("--zoom-wheel needs a count")?
                    .parse()?;
                wheel_zoom = true;
            }
            "--topmost" => top = true,
            "--hover" => {
                let at = arguments.next().ok_or("--hover needs x,y")?.to_owned();
                let count: u64 = arguments
                    .next()
                    .map(|a| a.parse())
                    .transpose()?
                    .unwrap_or(1);
                let (x, y) = at.split_once(',').ok_or("--hover needs x,y")?;
                hover = Some((x.parse()?, y.parse()?, count));
            }
            "--click" => {
                let at = arguments.next().ok_or("--click needs x,y")?;
                let (x, y) = at.split_once(',').ok_or("--click needs x,y")?;
                click = Some((x.parse()?, y.parse()?));
            }
            other => positional.push(other.to_string()),
        }
    }
    if positional.len() != 2 {
        return Err(
            "usage: window_shot <pid> <out.png> [--scroll n] [--zoom n] [--wait ms]".into(),
        );
    }
    let pid: u32 = positional[0].parse()?;
    let out = PathBuf::from(&positional[1]);

    let window = capture::find_window_of(pid).ok_or_else(|| format!("no window for pid {pid}"))?;
    if top {
        let raised = unsafe { capture::topmost(window) };
        println!("topmost: {raised}");
        std::thread::sleep(Duration::from_millis(150));
    }
    if let Some((x, y, count)) = hover {
        let mut moved = 0u64;
        for step in 0..count {
            let dx = (step as i32 % 7) * 23;
            let dy = (step as i32 % 5) * 17;
            if unsafe { capture::hover_with(window, x + dx, y + dy, 30) } {
                moved += 1;
            }
        }
        println!("hovered {moved}/{count} at {x},{y}");
    }
    if let Some((x, y)) = click {
        let clicked = unsafe { capture::click(window, x, y) };
        println!("clicked at {x},{y}: {clicked}");
        std::thread::sleep(Duration::from_millis(250));
    }
    if zooms != 0 {
        let focused = unsafe { capture::focus(window) };
        println!("focused the window: {focused}");
        std::thread::sleep(Duration::from_millis(200));
        let zoomed = if wheel_zoom {
            unsafe { capture::zoom_wheel_by(window, zooms, zoom_ms) }
        } else {
            let mut ok = true;
            for _ in 0..zooms {
                ok &= unsafe { capture::zoom_in(window) };
                std::thread::sleep(Duration::from_millis(zoom_ms));
            }
            ok
        };
        if !zoomed {
            println!("zoom was not posted");
        }
        std::thread::sleep(Duration::from_millis(wait));
    }
    if notches != 0 {
        let scrolled = unsafe { capture::scroll_by(window, notches, scroll_ms) };
        println!("scrolled {notches} notches: {scrolled}");
        std::thread::sleep(Duration::from_millis(wait));
    }

    if let Some((width, height)) = resize {
        let resized = unsafe { capture::resize(window, width, height) };
        println!("resized to {width}x{height}: {resized}");
        std::thread::sleep(Duration::from_millis(wait));
    }

    let shot = capture::capture(window).ok_or("capture failed")?;
    let mut rgba = shot.bgra.clone();
    for pixel in rgba.chunks_exact_mut(4) {
        pixel.swap(0, 2);
    }
    if let Some(parent) = out.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    image::save_buffer(
        &out,
        &rgba,
        shot.width,
        shot.height,
        image::ExtendedColorType::Rgba8,
    )?;
    println!(
        "wrote {} ({}x{} via {}, first pixel {:?})",
        out.display(),
        shot.width,
        shot.height,
        shot.method,
        shot.pixel(0, 0)
    );
    Ok(())
}
