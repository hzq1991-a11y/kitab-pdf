//! Diagnostic: does building and dropping the GPU renderer survive teardown?
//!
//! ```text
//! cargo run --release -p kitab-render-gpu --example teardown
//! ```

fn main() {
    for round in 1..=3 {
        eprintln!("round {round}: creating");
        let mut renderer = kitab_render_gpu::GpuRenderer::new().expect("gpu renderer");
        eprintln!("round {round}: adapter {}", renderer.adapter().name);
        renderer.clear();
        eprintln!("round {round}: dropping");
        drop(renderer);
        eprintln!("round {round}: dropped");
    }
    eprintln!("all rounds done");
}
