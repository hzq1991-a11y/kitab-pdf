//! Which part of a renderer lifecycle keeps the handles the process loses.
//!
//! The app's handle count grew while zooming and paging and stayed up after the
//! idle reaper had released the renderer (D28), so it is not the page textures:
//! `renderer_cycles` shows one open/drop cycle of [`GpuRenderer`] leaving ~112
//! handles behind. This builds the same pieces one at a time — wgpu instance,
//! adapter, device, then vello's pipelines — and prints the count after each
//! drop, so the leaking piece is visible instead of guessed at.
//!
//! ```text
//! cargo run --release --offline -p kitab-render-gpu --example renderer_steps
//! ```

use std::time::Duration;
use vello::wgpu;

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
    println!("start: {}", handles());

    let mut descriptor = wgpu::InstanceDescriptor::new_without_display_handle();
    descriptor.backends = wgpu::Backends::DX12;
    let instance = wgpu::Instance::new(descriptor);
    println!("instance open: {}", handles());

    let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
        power_preference: wgpu::PowerPreference::HighPerformance,
        compatible_surface: None,
        force_fallback_adapter: false,
        apply_limit_buckets: false,
    }))?;
    println!("adapter open: {}", handles());

    let (device, queue) = pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
        label: Some("kitab-render-gpu probe"),
        required_features: wgpu::Features::empty(),
        required_limits: adapter.limits(),
        experimental_features: wgpu::ExperimentalFeatures::disabled(),
        memory_hints: wgpu::MemoryHints::Performance,
        trace: wgpu::Trace::Off,
    }))?;
    println!("device open: {}", handles());

    let renderer = vello::Renderer::new(
        &device,
        vello::RendererOptions {
            antialiasing_support: vello::AaSupport::all(),
            ..Default::default()
        },
    )?;
    println!("vello pipelines open: {}", handles());

    drop(renderer);
    println!("vello pipelines dropped: {}", handles());
    std::thread::sleep(Duration::from_millis(300));
    drop(queue);
    println!("queue dropped: {}", handles());
    drop(device);
    println!("device dropped: {}", handles());
    std::thread::sleep(Duration::from_millis(300));
    drop(adapter);
    println!("adapter dropped: {}", handles());
    drop(instance);
    println!("instance dropped: {}", handles());
    Ok(())
}
