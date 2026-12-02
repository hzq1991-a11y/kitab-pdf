//! Does opening and dropping the GPU renderer leak process handles?
//!
//! The app's handle count grew while zooming and paging, and it *stayed* up
//! after the idle reaper had released the renderer, so the leak cannot be the
//! page textures (their handles now close with them, D28). What a renderer
//! lifecycle owns is the other suspect: a Direct3D 12 device, wgpu's instance
//! and adapters, vello's pipelines. This opens and drops one a few times and
//! prints the process's handle count around each cycle.
//!
//! ```text
//! cargo run --release --offline -p kitab-render-gpu --example renderer_cycles
//! ```

use kitab_render_gpu::GpuRenderer;
use std::time::Duration;

/// Live handles in this process.
#[cfg(windows)]
fn handles() -> u32 {
    use windows::Win32::System::Threading::{GetCurrentProcess, GetProcessHandleCount};

    let mut count = 0;
    // SAFETY: the current-process pseudo handle is always valid, and the call
    // only writes the one `u32` it is given.
    let _ = unsafe { GetProcessHandleCount(GetCurrentProcess(), &mut count) };
    count
}

#[cfg(not(windows))]
fn handles() -> u32 {
    0
}

fn main() -> anyhow::Result<()> {
    const CYCLES: usize = 3;
    println!("start: {} handles", handles());
    for cycle in 1..=CYCLES {
        let renderer = GpuRenderer::new()?;
        // One page-sized texture, so the cycle does the same warm-up the app's
        // first render does (pipelines, allocator, a shared resource).
        drop(kitab_render_gpu::interop::create_shared_texture(
            renderer.device(),
            1024,
            1400,
        )?);
        println!("cycle {cycle}: open {}", handles());
        drop(renderer);
        println!("cycle {cycle}: dropped {}", handles());
        std::thread::sleep(Duration::from_millis(500));
    }
    Ok(())
}
