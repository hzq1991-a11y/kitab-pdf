//! Wall-deadline cancellation probe. Deadlines expire independently of callback counts.
//! Usage: compile_cancel_deadline_probe PDF PAGE ROUNDS OUT [DETAIL] [cold]
//! `cold` builds a fresh `Pdf` for every cancellation sample, so the one-shot
//! content-stream decompression is inside the timed region.
use kitab_pdf_scene::device::{compile_page_at, compile_page_at_when};
use kitab_pdf_scene::hayro_syntax::Pdf;
use std::cell::{Cell, RefCell};
use std::time::{Duration, Instant};

fn main() {
    let args: Vec<_> = std::env::args().collect();
    let path = args.get(1).expect("PDF PAGE ROUNDS OUT [DETAIL] [cold]");
    let page: usize = args.get(2).unwrap().parse().unwrap();
    let rounds: usize = args.get(3).unwrap().parse().unwrap();
    let out = args.get(4).unwrap();
    let detail: f32 = args.get(5).map_or(2.0, |v| v.parse().unwrap());
    let cold = args.get(6).is_some_and(|v| v == "cold");
    assert!((1..=100).contains(&rounds));
    println!("deadline probe: {path} page={page} rounds={rounds} detail={detail} cold={cold}");
    let bytes = std::fs::read(path).expect("read PDF");
    let pdf = Pdf::new(bytes.clone()).expect("parse PDF");
    let mut live = Vec::new();
    let mut identical = true;
    for round in 0..(if cold { 0 } else { rounds }) {
        let plain;
        let checked;
        let plain_ms;
        let checked_ms;
        if round % 2 == 0 {
            let start = Instant::now();
            plain = compile_page_at(&pdf, page, detail).unwrap();
            plain_ms = start.elapsed().as_secs_f64() * 1000.0;
            let start = Instant::now();
            checked = compile_page_at_when(&pdf, page, detail, &|| true)
                .unwrap()
                .unwrap();
            checked_ms = start.elapsed().as_secs_f64() * 1000.0;
        } else {
            let start = Instant::now();
            checked = compile_page_at_when(&pdf, page, detail, &|| true)
                .unwrap()
                .unwrap();
            checked_ms = start.elapsed().as_secs_f64() * 1000.0;
            let start = Instant::now();
            plain = compile_page_at(&pdf, page, detail).unwrap();
            plain_ms = start.elapsed().as_secs_f64() * 1000.0;
        }
        identical &= plain.0 == checked.0
            && plain.1 == checked.1
            && plain.2.detail == checked.2.detail
            && plain.2.scaled_images == checked.2.scaled_images
            && plain.2.image_bytes == checked.2.image_bytes
            && format!("{:?}", plain.2.diagnostics) == format!("{:?}", checked.2.diagnostics);
        live.push(serde_json::json!({"round":round,"plain_ms":plain_ms,"checked_ms":checked_ms}));
    }
    let mut cancellations = Vec::new();
    for round in 0..rounds {
        let budgets = if round % 2 == 0 {
            [1, 4, 8, 16]
        } else {
            [16, 8, 4, 1]
        };
        for deadline_ms in budgets {
            let fresh;
            let pdf = if cold {
                fresh = Pdf::new(bytes.clone()).expect("parse PDF");
                &fresh
            } else {
                &pdf
            };
            let start = Instant::now();
            let deadline = Duration::from_millis(deadline_ms);
            let first_observed = Cell::new(None::<Duration>);
            let checks = RefCell::new(Vec::<Duration>::new());
            let check = || {
                let elapsed = start.elapsed();
                checks.borrow_mut().push(elapsed);
                if elapsed >= deadline {
                    first_observed.set(first_observed.get().or(Some(elapsed)));
                    false
                } else {
                    true
                }
            };
            let result = compile_page_at_when(pdf, page, detail, &check).unwrap();
            let elapsed = start.elapsed();
            let checks = checks.into_inner();
            let first = first_observed.get();
            assert_eq!(
                result.is_none(),
                first.is_some(),
                "observed cancellation cannot publish"
            );
            let max_gap = checks
                .windows(2)
                .map(|w| w[1] - w[0])
                .max()
                .unwrap_or_default();
            cancellations.push(serde_json::json!({
                "round": round, "deadline_ms": deadline_ms, "cancelled":result.is_none(),
                "cold": cold,
                "returned_ms": elapsed.as_secs_f64()*1000.0,
                "observed_ms": first.map(|v|v.as_secs_f64()*1000.0),
                "cancel_tail_ms": first.map(|_|elapsed.saturating_sub(deadline).as_secs_f64()*1000.0),
                "observation_delay_ms": first.map(|v|v.saturating_sub(deadline).as_secs_f64()*1000.0),
                "unwind_ms": first.map(|v|elapsed.saturating_sub(v).as_secs_f64()*1000.0),
                "max_check_gap_ms": max_gap.as_secs_f64()*1000.0,
                "checks_ms": checks.iter().map(|v|v.as_secs_f64()*1000.0).collect::<Vec<_>>()
            }));
        }
    }
    let report = serde_json::json!({"path":path,"page":page,"detail":detail,"rounds":rounds,"cold":cold,"identity_checked":!cold,"identical":identical,"live":live,"cancellations":cancellations});
    std::fs::write(out, serde_json::to_vec_pretty(&report).unwrap()).unwrap();
    assert!(identical, "normal-path scenes differ");
    println!("deadline probe: identical={identical}; wrote {out}");
}
