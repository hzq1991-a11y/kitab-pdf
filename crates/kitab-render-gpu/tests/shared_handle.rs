//! A page texture is shared with the window by an NT handle; the handle owns a
//! reference to the allocation (D28). `CreateSharedHandle` hands one out and it
//! has to be closed when the texture goes, or the page stays in video memory
//! after both devices have let go of it — the "zoom and page turns mixed, the
//! memory never comes back" report.
//!
//! Check each exported handle itself: driver worker/event handles can appear
//! asynchronously, so the process-wide count cannot establish ownership here.
#![cfg(windows)]

use kitab_render_gpu::{GpuRenderer, interop};
use windows::Win32::Foundation::{ERROR_INVALID_HANDLE, GetHandleInformation, HANDLE};

#[test]
fn a_page_texture_closes_its_share_handle_when_dropped() {
    let renderer = GpuRenderer::new().expect("a Direct3D 12 adapter");
    // Hold all allocations before checking drops. No subsequent texture creation
    // can reuse a just-closed handle and hide the ownership result.
    let textures: Vec<_> = (0..8)
        .map(|_| {
            interop::create_shared_texture(renderer.device(), 256, 256).expect("a shared texture")
        })
        .collect();
    for texture in textures {
        let handle = HANDLE(texture.handle as usize as *mut std::ffi::c_void);
        let mut flags = 0;
        unsafe { GetHandleInformation(handle, &mut flags) }
            .expect("the live texture must own a valid NT share handle");
        drop(texture);
        let error = unsafe { GetHandleInformation(handle, &mut flags) }
            .expect_err("dropping a texture must close its exported NT handle");
        assert_eq!(error.code(), ERROR_INVALID_HANDLE.to_hresult());
    }
}
