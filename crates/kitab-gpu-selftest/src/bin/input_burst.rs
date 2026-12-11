//! Inject a bounded burst of wheel input into an existing Kitab window.
//!
//! ```text
//! input_burst <pid> <events.json> --scroll N|--zoom-wheel N --interval-ms N
//! ```
//!
//! This deliberately does not capture or focus the target window. Timestamps
//! record both the injector's wall clock and its monotonic clock; the app-side
//! trace anchor is required to map these to the render trace clock.

#[cfg(not(windows))]
fn main() {
    eprintln!("input_burst is Windows-only");
    std::process::exit(2);
}

#[cfg(windows)]
#[path = "../capture.rs"]
mod capture;
#[cfg(windows)]
#[path = "../shared.rs"]
mod shared;

#[cfg(windows)]
use serde_json::json;
#[cfg(windows)]
use std::io::Write;
#[cfg(windows)]
use std::path::PathBuf;
#[cfg(windows)]
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[cfg(windows)]
fn main() {
    if let Err(error) = run() {
        eprintln!("FAIL: {error}");
        std::process::exit(1);
    }
}

#[cfg(windows)]
fn run() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args().skip(1);
    let pid: u32 = args.next().ok_or(usage())?.parse()?;
    let out = PathBuf::from(args.next().ok_or(usage())?);
    let mut mode: Option<(&str, i32)> = None;
    let mut interval_ms: Option<u64> = None;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--scroll" | "--zoom-wheel" => {
                if mode.is_some() {
                    return Err("choose exactly one of --scroll or --zoom-wheel".into());
                }
                let count: i32 = args.next().ok_or(usage())?.parse()?;
                let magnitude = count.unsigned_abs();
                if !(1..=1000).contains(&magnitude) {
                    return Err("event count must be between 1 and 1000".into());
                }
                mode = Some((
                    if arg == "--scroll" {
                        "scroll"
                    } else {
                        "zoom-wheel"
                    },
                    count,
                ));
            }
            "--interval-ms" => {
                let value: u64 = args.next().ok_or(usage())?.parse()?;
                if value > 1000 {
                    return Err("interval-ms must be between 0 and 1000".into());
                }
                interval_ms = Some(value);
            }
            "--help" | "-h" => {
                println!("{}", usage());
                return Ok(());
            }
            _ => return Err(usage().into()),
        }
    }
    let (kind, count) = mode.ok_or(usage())?;
    let interval_ms = interval_ms.ok_or(usage())?;
    let window = capture::find_window_of(pid).ok_or_else(|| format!("no window for pid {pid}"))?;
    println!(
        "input_burst: pid={pid} events={} output={}",
        count.abs(),
        out.display()
    );
    std::io::stdout().flush()?;

    let origin = Instant::now();
    let mut events = Vec::with_capacity(count.unsigned_abs() as usize);
    let delta = count.signum();
    for index in 0..count.unsigned_abs() {
        if index != 0 && interval_ms != 0 {
            std::thread::sleep(Duration::from_millis(interval_ms));
        }
        let mono_before = origin.elapsed().as_nanos();
        let unix_before = unix_ns()?;
        let posted = unsafe {
            if kind == "scroll" {
                capture::scroll_by(window, delta, 0)
            } else {
                capture::zoom_wheel_by(window, delta, 0)
            }
        };
        let unix_after = unix_ns()?;
        let mono_after = origin.elapsed().as_nanos();
        events.push(json!({
            "index": index,
            "kind": kind,
            "delta": delta,
            "posted": posted,
            "unix_before_ns": unix_before,
            "unix_after_ns": unix_after,
            "mono_before_ns": mono_before,
            "mono_after_ns": mono_after,
            "elapsed_ns": mono_after.saturating_sub(mono_before),
            "interval_ms": interval_ms,
        }));
        if !posted {
            return Err(format!("input event {index} was not posted").into());
        }
    }
    if let Some(parent) = out.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    let document = json!({
        "pid": pid,
        "kind": kind,
        "count": count.unsigned_abs(),
        "interval_ms": interval_ms,
        "events": events,
    });
    std::fs::write(&out, serde_json::to_vec_pretty(&document)?)?;
    println!("input_burst: wrote {}", out.display());
    Ok(())
}

#[cfg(windows)]
fn unix_ns() -> Result<u128, Box<dyn std::error::Error>> {
    Ok(SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos())
}

#[cfg(windows)]
fn usage() -> &'static str {
    "usage: input_burst <pid> <events.json> (--scroll N|--zoom-wheel N) --interval-ms N"
}
