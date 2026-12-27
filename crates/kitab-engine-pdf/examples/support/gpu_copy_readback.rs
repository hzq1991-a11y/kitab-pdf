// Diagnostic helpers reused from tests/gpu.rs and scene_flight_probe.rs.
pub fn read_shared(handle: u64, width: u32, height: u32) -> Vec<u8> {
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::Graphics::Direct3D::D3D_FEATURE_LEVEL_11_0;
    use windows::Win32::Graphics::Direct3D11::{
        D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_MAP_READ,
        D3D11_MAPPED_SUBRESOURCE, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING,
        D3D11CreateDevice, ID3D11Device, ID3D11Device1, ID3D11DeviceContext, ID3D11Texture2D,
    };
    use windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC;
    use windows::core::Interface;

    unsafe {
        let mut device = None;
        let mut context = None;
        D3D11CreateDevice(
            None,
            windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_HARDWARE,
            windows::Win32::Foundation::HMODULE::default(),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            Some(&[D3D_FEATURE_LEVEL_11_0]),
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            Some(&mut context),
        )
        .expect("a Direct3D 11 device");
        let device: ID3D11Device = device.expect("device");
        let context: ID3D11DeviceContext = context.expect("context");
        let device1: ID3D11Device1 = device.cast().expect("Direct3D 11.1");
        let texture: ID3D11Texture2D = device1
            .OpenSharedResource1(HANDLE(handle as usize as *mut _))
            .expect("opening the engine's shared texture");

        let mut desc = D3D11_TEXTURE2D_DESC::default();
        texture.GetDesc(&mut desc);
        assert_eq!((desc.Width, desc.Height), (width, height), "texture size");

        let staging = D3D11_TEXTURE2D_DESC {
            Width: width,
            Height: height,
            MipLevels: 1,
            ArraySize: 1,
            Format: desc.Format,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_STAGING,
            BindFlags: 0,
            CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
            MiscFlags: 0,
        };
        let mut copy = None;
        device
            .CreateTexture2D(&staging, None, Some(&mut copy))
            .expect("a staging texture");
        let copy: ID3D11Texture2D = copy.expect("staging");
        context.CopyResource(&copy, &texture);
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        context
            .Map(&copy, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
            .expect("mapping the staging texture");
        let bpp = if desc.Format == windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_R8_UNORM {
            1
        } else {
            4
        };
        let row = (width * bpp) as usize;
        let mut bytes = Vec::with_capacity(row * height as usize);
        for y in 0..height as usize {
            let source = (mapped.pData as *const u8).add(y * mapped.RowPitch as usize);
            bytes.extend_from_slice(std::slice::from_raw_parts(source, row));
        }
        context.Unmap(&copy, 0);
        bytes
    }
}

pub fn compare_pixels(
    path: &std::path::Path,
    pixels: &[u8],
    width: u32,
    height: u32,
    mask: bool,
) -> serde_json::Value {
    if !path.is_file() {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        image::save_buffer(
            path,
            pixels,
            width,
            height,
            if mask {
                image::ColorType::L8
            } else {
                image::ColorType::Rgba8
            },
        )
        .unwrap();
    }
    let reference = image::open(path).unwrap();
    assert_eq!((reference.width(), reference.height()), (width, height));
    let reference = if mask {
        reference.into_luma8().into_raw()
    } else {
        reference.into_rgba8().into_raw()
    };
    assert_eq!(reference.len(), pixels.len());
    let mut max = 0u8;
    let mut changed = 0usize;
    let mut over_one = 0usize;
    let mut alpha_changed = 0usize;
    let mut sum = 0u64;
    for (index, (a, b)) in reference.iter().zip(pixels).enumerate() {
        let d = a.abs_diff(*b);
        max = max.max(d);
        changed += usize::from(d != 0);
        over_one += usize::from(d > 1);
        sum += u64::from(d);
        if !mask && index % 4 == 3 {
            alpha_changed += usize::from(d != 0);
        }
    }
    serde_json::json!({"max":max,"changed_channels":changed,"over_one":over_one,"sum":sum,"bytes":pixels.len(),"alpha_changed":alpha_changed})
}

#[cfg(windows)]
pub fn process_memory() -> serde_json::Value {
    use std::ffi::c_void;
    // PROCESS_MEMORY_COUNTERS_EX has the base structure plus PrivateUsage.
    // The OS peak counters include transient allocations between our samples.
    #[repr(C)]
    #[derive(Default)]
    struct Counters {
        cb: u32,
        faults: u32,
        peak_working: usize,
        working: usize,
        peak_paged_pool: usize,
        paged_pool: usize,
        peak_nonpaged_pool: usize,
        nonpaged_pool: usize,
        pagefile: usize,
        peak_pagefile: usize,
        private: usize,
    }
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetCurrentProcess() -> *mut c_void;
        fn K32GetProcessMemoryInfo(process: *mut c_void, counters: *mut Counters, size: u32)
        -> i32;
    }
    let mut counters = Counters::default();
    counters.cb = std::mem::size_of::<Counters>() as u32;
    let ok = unsafe {
        K32GetProcessMemoryInfo(
            GetCurrentProcess(),
            &mut counters,
            std::mem::size_of::<Counters>() as u32,
        )
    };
    assert_ne!(
        ok,
        0,
        "GetProcessMemoryInfo: {}",
        std::io::Error::last_os_error()
    );
    serde_json::json!({"working_bytes":counters.working,"peak_working_bytes":counters.peak_working,
        "private_bytes":counters.private,"peak_commit_bytes":counters.peak_pagefile})
}
#[cfg(not(windows))]
pub fn process_memory() -> serde_json::Value {
    serde_json::Value::Null
}
