//! How much video memory an *idle* renderer holds once its pages are gone.
//!
//! The idle reaper drops the whole renderer, which releases its page textures
//! but also throws away the Direct3D 12 device and vello's pipelines — and each
//! lifecycle leaks ~112 process handles (see `renderer_cycles`). Releasing only
//! the textures would keep the handles, but only makes sense if the renderer's
//! own footprint is small compared to a released one. This prints markers
//! around creating one, idling, then dropping it; sample the process's
//! `\GPU Process Memory(pid_N*)\Dedicated Usage` and `Local Usage` from outside
//! (`Local` is the real number, see D28).
//!
//! ```text
//! cargo run --release --offline -p kitab-render-gpu --example renderer_footprint
//! ```

use kitab_render_gpu::GpuRenderer;
use std::time::Duration;

fn main() -> anyhow::Result<()> {
    println!("marker: open");
    let renderer = GpuRenderer::new()?;
    println!("marker: ready");
    std::thread::sleep(Duration::from_secs(10));

    drop(renderer);
    println!("marker: dropped");
    std::thread::sleep(Duration::from_secs(10));
    println!("marker: done");
    Ok(())
}
