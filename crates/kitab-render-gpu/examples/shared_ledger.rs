//! What the video memory counters say about a shared page texture's lifetime.
//!
//! A page texture is a Direct3D 12 committed resource shared by NT handle with
//! the window's Direct3D 11 device (D17/D18). Freeing one is supposed to give
//! the allocation back; this prints markers around creating and dropping a
//! batch so an outside `Get-Counter` can see which counter actually moves.
//!
//! Run it, and sample the process's `\GPU Process Memory(pid_N*)\Dedicated
//! Usage` (what Task Manager shows), `Local Usage`, `Non Local Usage` and the
//! adapter's `Dedicated Usage` on a timer:
//!
//! ```text
//! cargo run --release --offline -p kitab-render-gpu --example shared_ledger
//! ```

use kitab_render_gpu::{GpuRenderer, interop};
use std::time::Duration;

fn main() -> anyhow::Result<()> {
    const COUNT: usize = 20;
    const W: u32 = 1600;
    const H: u32 = 1900;
    let renderer = GpuRenderer::new()?;
    // One warm-up texture, so the first allocation's device set-up is not part
    // of the batch being watched.
    drop(interop::create_shared_texture(renderer.device(), 64, 64)?);
    std::thread::sleep(Duration::from_secs(2));
    println!("baseline: renderer up, nothing held");

    let mut kept = Vec::new();
    for _ in 0..COUNT {
        kept.push(interop::create_shared_texture(renderer.device(), W, H)?);
    }
    let mb = (COUNT as u64) * u64::from(W) * u64::from(H) * 4 / (1024 * 1024);
    println!("created {COUNT} shared {W}x{H} textures ({mb} MB): marked");
    std::thread::sleep(Duration::from_secs(10));

    drop(kept);
    println!("dropped all {COUNT}: marked");
    std::thread::sleep(Duration::from_secs(20));

    drop(renderer);
    println!("dropped the renderer: marked");
    std::thread::sleep(Duration::from_secs(15));

    println!("done");
    Ok(())
}
