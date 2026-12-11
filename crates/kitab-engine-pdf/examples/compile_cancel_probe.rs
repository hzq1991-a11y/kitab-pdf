//! Compile-cost and cancellation-latency probe for `compile_page_at_when` (D68).
//!
//! Usage: `compile_cancel_probe <pdf> <page> <rounds> <out.json>`
//!
//! Alternates the unchecked path with an always-live checked path so both see
//! the same warm caches, then measures how long a request takes to abort when
//! demand expires after 1, 8 and 32 samples.
use kitab_pdf_scene::device::{compile_page_at, compile_page_at_when};
use kitab_pdf_scene::hayro_syntax::Pdf;
use std::cell::Cell;
use std::rc::Rc;
use std::time::Instant;

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let path = args.get(1).expect("PDF PAGE ROUNDS OUT");
    let page: usize = args
        .get(2)
        .and_then(|value| value.parse().ok())
        .expect("PAGE");
    let rounds: usize = args
        .get(3)
        .and_then(|value| value.parse().ok())
        .unwrap_or(7);
    let out = args.get(4).expect("OUT");

    let bytes = std::fs::read(path).expect("read pdf");
    let pdf = Pdf::new(bytes).expect("parse pdf");

    let mut unchecked = Vec::new();
    let mut checked = Vec::new();
    let mut identical = true;
    for _ in 0..rounds {
        let started = Instant::now();
        let plain = compile_page_at(&pdf, page, 2.0).expect("unchecked compile");
        unchecked.push(started.elapsed().as_secs_f64() * 1000.);

        let started = Instant::now();
        let cooperative = compile_page_at_when(&pdf, page, 2.0, &|| true)
            .expect("checked compile")
            .expect("always-live demand cannot cancel");
        checked.push(started.elapsed().as_secs_f64() * 1000.);
        identical &= plain.0 == cooperative.0
            && plain.1 == cooperative.1
            && plain.2.detail == cooperative.2.detail
            && plain.2.scaled_images == cooperative.2.scaled_images
            && plain.2.image_bytes == cooperative.2.image_bytes
            && format!("{:?}", plain.2.diagnostics) == format!("{:?}", cooperative.2.diagnostics);
    }

    let mut aborts = Vec::new();
    for budget in [1usize, 8, 32] {
        let started = Instant::now();
        let calls = Rc::new(Cell::new(0));
        let counter = calls.clone();
        let check = move || {
            let seen = counter.get();
            counter.set(seen + 1);
            seen < budget
        };
        let result = compile_page_at_when(&pdf, page, 2.0, &check).expect("abort compile");
        let ms = started.elapsed().as_secs_f64() * 1000.;
        aborts.push(serde_json::json!({
            "budget": budget,
            "ms": ms,
            "cancelled": result.is_none(),
            "samples": calls.get(),
        }));
    }

    let report = serde_json::json!({
        "path": path,
        "page": page,
        "rounds": rounds,
        "unchecked_ms": unchecked,
        "checked_ms": checked,
        "identical": identical,
        "aborts": aborts,
    });
    std::fs::write(out, serde_json::to_vec_pretty(&report).unwrap()).unwrap();
    println!(
        "identical={identical} unchecked_median={:.2} checked_median={:.2}",
        median(&unchecked),
        median(&checked)
    );
}

fn median(values: &[f64]) -> f64 {
    let mut sorted = values.to_vec();
    sorted.sort_by(f64::total_cmp);
    sorted[sorted.len() / 2]
}
