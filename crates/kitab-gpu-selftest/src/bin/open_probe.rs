//! Probe: which Direct3D 12 texture description can a Direct3D 11 device open
//! with `OpenSharedResource1`?
//!
//! The G2 window path failed with `E_INVALIDARG` opening vello's render target,
//! whose only unusual properties are its format (`R8G8B8A8_UNORM`) and its
//! `ALLOW_UNORDERED_ACCESS` flag (vello needs storage binding). This walks the
//! combinations, because the answer decides how the page texture is created.
//!
//! ```text
//! cargo run --release -p kitab-gpu-selftest --bin open_probe
//! ```

use windows::Win32::Graphics::Direct3D::D3D_FEATURE_LEVEL_11_0;
use windows::Win32::Graphics::Direct3D11::{
    D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_SDK_VERSION, D3D11CreateDevice, ID3D11Device,
    ID3D11Device1, ID3D11Texture2D,
};
use windows::Win32::Graphics::Direct3D12::{
    D3D12_HEAP_FLAG_SHARED, D3D12_HEAP_PROPERTIES, D3D12_HEAP_TYPE_DEFAULT, D3D12_RESOURCE_DESC,
    D3D12_RESOURCE_DIMENSION_TEXTURE2D, D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET,
    D3D12_RESOURCE_FLAG_ALLOW_SIMULTANEOUS_ACCESS, D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
    D3D12_RESOURCE_FLAGS, D3D12_RESOURCE_STATE_COMMON, D3D12_TEXTURE_LAYOUT_UNKNOWN,
    D3D12CreateDevice, ID3D12Device, ID3D12DeviceChild, ID3D12Resource,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_SAMPLE_DESC,
};
use windows::core::Interface;

fn main() -> windows::core::Result<()> {
    unsafe {
        let mut device = None;
        D3D12CreateDevice(None, D3D_FEATURE_LEVEL_11_0, &mut device)?;
        let device: ID3D12Device = device.expect("a Direct3D 12 device");

        let mut d3d11 = None;
        let mut context = None;
        D3D11CreateDevice(
            None,
            windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_HARDWARE,
            windows::Win32::Foundation::HMODULE::default(),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            Some(&[D3D_FEATURE_LEVEL_11_0]),
            D3D11_SDK_VERSION,
            Some(&mut d3d11),
            None,
            Some(&mut context),
        )?;
        let d3d11: ID3D11Device = d3d11.expect("a Direct3D 11 device");
        let d3d11_1: ID3D11Device1 = d3d11.cast()?;

        let render_target = D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET;
        let unordered = D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS;
        let simultaneous = D3D12_RESOURCE_FLAG_ALLOW_SIMULTANEOUS_ACCESS;

        let variants = [
            (
                "R8G8B8A8 rt|simult",
                DXGI_FORMAT_R8G8B8A8_UNORM,
                render_target | simultaneous,
            ),
            (
                "R8G8B8A8 uav|simult",
                DXGI_FORMAT_R8G8B8A8_UNORM,
                unordered | simultaneous,
            ),
            (
                "R8G8B8A8 rt|uav|simult",
                DXGI_FORMAT_R8G8B8A8_UNORM,
                render_target | unordered | simultaneous,
            ),
            (
                "B8G8R8A8 rt|simult",
                DXGI_FORMAT_B8G8R8A8_UNORM,
                render_target | simultaneous,
            ),
            (
                "B8G8R8A8 uav|simult",
                DXGI_FORMAT_B8G8R8A8_UNORM,
                unordered | simultaneous,
            ),
            (
                "B8G8R8A8 rt|uav|simult",
                DXGI_FORMAT_B8G8R8A8_UNORM,
                render_target | unordered | simultaneous,
            ),
            (
                "R8G8B8A8 uav (no simult)",
                DXGI_FORMAT_R8G8B8A8_UNORM,
                unordered,
            ),
        ];

        for (name, format, flags) in variants {
            let heap = D3D12_HEAP_PROPERTIES {
                Type: D3D12_HEAP_TYPE_DEFAULT,
                ..Default::default()
            };
            let desc = D3D12_RESOURCE_DESC {
                Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
                Alignment: 0,
                Width: 64,
                Height: 64,
                DepthOrArraySize: 1,
                MipLevels: 1,
                Format: format,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Layout: D3D12_TEXTURE_LAYOUT_UNKNOWN,
                Flags: D3D12_RESOURCE_FLAGS(flags.0),
            };
            let mut resource = None;
            let created = device.CreateCommittedResource(
                &heap,
                D3D12_HEAP_FLAG_SHARED,
                &desc,
                D3D12_RESOURCE_STATE_COMMON,
                None,
                &mut resource,
            );
            if created.is_err() {
                println!("{name:<26} commit FAILED {created:?}");
                continue;
            }
            let resource: ID3D12Resource = resource.expect("a texture");
            let child: ID3D12DeviceChild = resource.cast()?;
            let handle =
                device.CreateSharedHandle(&child, None, 0x1000_0000, windows::core::PCWSTR::null());
            let Ok(handle) = handle else {
                println!("{name:<26} CreateSharedHandle FAILED {handle:?}");
                continue;
            };
            let opened: windows::core::Result<ID3D11Texture2D> =
                d3d11_1.OpenSharedResource1(handle);
            match opened {
                Ok(_) => println!("{name:<26} open OK"),
                Err(error) => println!("{name:<26} open FAILED {error}"),
            }
        }
    }
    Ok(())
}
