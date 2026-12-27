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
    let mut wheel_units: Option<i32> = None;
    let mut replay = None;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--scroll" | "--zoom-wheel" | "--zoom-wheel-units" => {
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
                    } else if arg == "--zoom-wheel-units" {
                        "zoom-wheel-units"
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
            "--wheel-units" => {
                wheel_units = Some(args.next().ok_or(usage())?.parse()?);
            }
            "--replay" => replay = Some(PathBuf::from(args.next().ok_or(usage())?)),
            "--help" | "-h" => {
                println!("{}", usage());
                return Ok(());
            }
            _ => return Err(usage().into()),
        }
    }
    let schedule: Vec<(String, i32, u64)> = if let Some(path) = &replay {
        if mode.is_some() || interval_ms.is_some() || wheel_units.is_some() {
            return Err("--replay cannot be combined with generated input".into());
        }
        let trace: serde_json::Value = serde_json::from_slice(&std::fs::read(path)?)?;
        let rows = trace["events"].as_array().ok_or("trace needs events")?;
        if rows.is_empty() || rows.len() > 1000 {
            return Err("trace needs 1..=1000 events".into());
        }
        let first = rows[0]["mono_before_ns"]
            .as_u64()
            .ok_or("missing event clock")?;
        let mut previous = 0;
        let mut schedule = Vec::with_capacity(rows.len());
        for row in rows {
            let kind = row["kind"].as_str().ok_or("missing event kind")?;
            let delta = row["delta"].as_i64().ok_or("missing event delta")?;
            let offset = row["mono_before_ns"]
                .as_u64()
                .ok_or("missing event clock")?
                .checked_sub(first)
                .ok_or("event clock precedes origin")?;
            let valid_delta = match kind {
                "scroll" | "zoom-wheel" => matches!(delta, -1 | 1),
                "zoom-wheel-units" => (-1200..=1200).contains(&delta) && delta != 0,
                _ => false,
            };
            if !valid_delta || offset < previous || offset > 30_000_000_000 {
                return Err("invalid event kind, delta or clock (maximum 30 seconds)".into());
            }
            schedule.push((kind.to_string(), delta as i32, offset));
            previous = offset;
        }
        schedule
    } else {
        let (kind, count) = mode.ok_or(usage())?;
        let interval = interval_ms.ok_or(usage())?;
        if kind == "zoom-wheel-units"
            && !wheel_units.is_some_and(|units| (-1200..=1200).contains(&units) && units != 0)
        {
            return Err("--zoom-wheel-units needs --wheel-units in -1200..=1200, nonzero".into());
        }
        (0..count.unsigned_abs())
            .map(|index| {
                let delta = if kind == "zoom-wheel-units" {
                    wheel_units.unwrap_or(0)
                } else {
                    count.signum()
                };
                (
                    kind.to_string(),
                    delta,
                    u64::from(index) * interval * 1_000_000,
                )
            })
            .collect()
    };
    let window = capture::find_window_of(pid).ok_or_else(|| format!("no window for pid {pid}"))?;
    println!(
        "input_burst: pid={pid} events={} output={}",
        schedule.len(),
        out.display()
    );
    std::io::stdout().flush()?;

    let origin = Instant::now();
    let mut events = Vec::with_capacity(schedule.len());
    for (index, (kind, delta, scheduled_ns)) in schedule.iter().enumerate() {
        let target = Duration::from_nanos(*scheduled_ns);
        if let Some(wait) = target.checked_sub(origin.elapsed()) {
            std::thread::sleep(wait);
        }
        let mono_before = origin.elapsed().as_nanos();
        let unix_before = unix_ns()?;
        let posted = unsafe {
            if kind == "scroll" {
                capture::scroll_by(window, *delta, 0)
            } else if kind == "zoom-wheel" {
                capture::zoom_wheel_by(window, *delta, 0)
            } else {
                capture::zoom_wheel_units_by(window, *delta, 0)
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
            "scheduled_ns": scheduled_ns,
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
        "replay": replay,
        "count": schedule.len(),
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
    "usage: input_burst <pid> <events.json> ((--scroll N|--zoom-wheel N|--zoom-wheel-units N --wheel-units U) --interval-ms N | --replay trace.json)"
}
