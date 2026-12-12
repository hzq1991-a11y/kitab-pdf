//! A page texture is shared with the window by an NT handle; the handle owns a
//! reference to the allocation (D28). `CreateSharedHandle` hands one out and it
//! has to be closed when the texture goes, or the page stays in video memory
//! after both devices have let go of it — the "zoom and page turns mixed, the
//! memory never comes back" report.
//!
//! Check each exported handle itself: driver worker/event handles can appear
//! asynchronously, so the process-wide count cannot establish ownership here.
#![cfg(windows)]

use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};

use kitab_render_gpu::{GpuRenderer, interop};
use windows::Win32::Foundation::{
    CompareObjectHandles, DUPLICATE_SAME_ACCESS, DuplicateHandle, HANDLE,
};
use windows::Win32::System::Threading::GetCurrentProcess;

/// Keep the kernel object alive so that closing/reusing the exported handle's
/// numeric slot cannot also recycle the object identity used by the assertion.
fn object_witness(handle: HANDLE) -> OwnedHandle {
    let mut duplicate = HANDLE::default();
    unsafe {
        let process = GetCurrentProcess();
        DuplicateHandle(
            process,
            handle,
            process,
            &mut duplicate,
            0,
            false,
            DUPLICATE_SAME_ACCESS,
        )
        .expect("duplicate the live exported handle");
        OwnedHandle::from_raw_handle(duplicate.0)
    }
}

#[test]
fn a_page_texture_closes_its_share_handle_when_dropped() {
    let renderer = GpuRenderer::new().expect("a Direct3D 12 adapter");
    // Hold all allocations before checking drops. Driver threads may still
    // allocate handles during destruction, so numeric validity alone is not an
    // ownership check even when this test creates no further textures.
    let textures: Vec<_> = (0..8)
        .map(|_| {
            interop::create_shared_texture(renderer.device(), 256, 256).expect("a shared texture")
        })
        .collect();
    for texture in textures {
        let handle = HANDLE(texture.handle as usize as *mut std::ffi::c_void);
        let witness = object_witness(handle);
        let witness_handle = HANDLE(witness.as_raw_handle());
        assert!(
            unsafe { CompareObjectHandles(handle, witness_handle) }.as_bool(),
            "the live exported handle must refer to the witnessed allocation"
        );
        drop(texture);
        assert!(
            !unsafe { CompareObjectHandles(handle, witness_handle) }.as_bool(),
            "dropping a texture must close its exported handle to the witnessed allocation"
        );
    }
}
