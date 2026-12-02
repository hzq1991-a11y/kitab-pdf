//! A page texture is shared with the window by an NT handle; the handle owns a
//! reference to the allocation (D28). `CreateSharedHandle` hands one out and it
//! has to be closed when the texture goes, or the page stays in video memory
//! after both devices have let go of it — the "zoom and page turns mixed, the
//! memory never comes back" report.
//!
//! The test watches the process's handle count rather than the video memory (a
//! number the video memory manager can page out and no portable API reports
//! synchronously). Every shared texture takes exactly one handle, so eight
//! created-and-dropped textures must leave the count where it was.
#![cfg(windows)]

use kitab_render_gpu::{GpuRenderer, interop};

#[test]
fn a_page_texture_closes_its_share_handle_when_dropped() {
    let renderer = GpuRenderer::new().expect("a Direct3D 12 adapter");
    // Warm-up: the first texture may also create the device's internal handles.
    drop(
        interop::create_shared_texture(renderer.device(), 256, 256)
            .expect("a warm-up shared texture"),
    );
    std::thread::sleep(std::time::Duration::from_millis(50));

    let before = handles();
    for _ in 0..8 {
        let texture =
            interop::create_shared_texture(renderer.device(), 256, 256).expect("a shared texture");
        drop(texture);
    }
    std::thread::sleep(std::time::Duration::from_millis(50));
    let after = handles();

    assert!(
        after <= before + 1,
        "{} handles stayed open after eight textures went (before {before}, after {after}); \
         the NT handle from CreateSharedHandle is not being closed",
        after.saturating_sub(before)
    );
}

#[cfg(windows)]
fn handles() -> u32 {
    use windows::Win32::System::Threading::{GetCurrentProcess, GetProcessHandleCount};
    let mut count = 0u32;
    unsafe { GetProcessHandleCount(GetCurrentProcess(), &mut count) }.expect("handle count");
    count
}
