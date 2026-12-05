//! Producer side of the G1 gate: a Direct3D 12 texture shared by NT handle.
//!
//! This is what `kitab-render-gpu` will do on wgpu's own device later (decisions
//! D17): a `SHARED | ALLOW_SIMULTANEOUS_ACCESS` render target, exported with
//! `CreateSharedHandle`, then opened by Direct3D 11 — GPUI's device — and
//! sampled in place. Nothing is read back for the window to show it.

use std::ffi::c_void;

use windows::Win32::Foundation::HANDLE;
use windows::Win32::Graphics::Direct3D::D3D_FEATURE_LEVEL_11_0;
use windows::Win32::Graphics::Direct3D11::{
    D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_MAP_READ,
    D3D11_MAPPED_SUBRESOURCE, D3D11_RENDER_TARGET_VIEW_DESC, D3D11_RTV_DIMENSION_TEXTURE2D,
    D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING, D3D11CreateDevice, ID3D11Device,
    ID3D11Device1, ID3D11DeviceContext, ID3D11RenderTargetView, ID3D11Texture2D,
};
use windows::Win32::Graphics::Direct3D12::{
    D3D12_HEAP_FLAG_SHARED, D3D12_HEAP_PROPERTIES, D3D12_HEAP_TYPE_DEFAULT, D3D12_RESOURCE_DESC,
    D3D12_RESOURCE_DIMENSION_TEXTURE2D, D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET,
    D3D12_RESOURCE_FLAG_ALLOW_SIMULTANEOUS_ACCESS, D3D12_RESOURCE_STATE_COMMON,
    D3D12_TEXTURE_LAYOUT_UNKNOWN, D3D12CreateDevice, ID3D12Device, ID3D12Resource,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};
use windows::core::{Interface, PCWSTR, Result};

/// A green RGBA clear, the same bytes whichever channel order the texture has.
pub const GREEN: [f32; 4] = [0.0, 1.0, 0.0, 1.0];

/// The shared texture plus the Direct3D 11 objects that write and read it.
///
/// `handle` is the NT handle a consumer (GPUI's device) opens; the Direct3D 12
/// resource must outlive every opened view, so this struct is kept alive for
/// the whole process.
pub struct SharedTexture {
    _device: ID3D12Device,
    _resource: ID3D12Resource,
    handle: HANDLE,
    width: u32,
    height: u32,
    /// A second device, like the interop spike's: the texture is writable from
    /// Direct3D 11 as well, which is how the spike proved the sharing works.
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    texture: ID3D11Texture2D,
    view: ID3D11RenderTargetView,
    /// `D3D11_TEXTURE2D_DESC` of the shared texture (for the staging copy).
    desc: D3D11_TEXTURE2D_DESC,
}

impl SharedTexture {
    /// Create a shared, simultaneously-accessible BGRA render target and clear
    /// it green through Direct3D 11.
    pub fn new_green(width: u32, height: u32) -> Result<Self> {
        unsafe {
            let mut device = None;
            D3D12CreateDevice(None, D3D_FEATURE_LEVEL_11_0, &mut device)?;
            let device: ID3D12Device = device.expect("a Direct3D 12 device");

            let heap = D3D12_HEAP_PROPERTIES {
                Type: D3D12_HEAP_TYPE_DEFAULT,
                ..Default::default()
            };
            let desc = D3D12_RESOURCE_DESC {
                Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
                Alignment: 0,
                Width: u64::from(width),
                Height: height,
                DepthOrArraySize: 1,
                MipLevels: 1,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Layout: D3D12_TEXTURE_LAYOUT_UNKNOWN,
                Flags: D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET
                    | D3D12_RESOURCE_FLAG_ALLOW_SIMULTANEOUS_ACCESS,
            };
            let mut resource = None;
            device.CreateCommittedResource(
                &heap,
                D3D12_HEAP_FLAG_SHARED,
                &desc,
                D3D12_RESOURCE_STATE_COMMON,
                None,
                &mut resource,
            )?;
            let resource: ID3D12Resource = resource.expect("a Direct3D 12 texture");

            // D17: the resource must be cast to ID3D12DeviceChild and Access
            // must be GENERIC_ALL, or CreateSharedHandle says E_INVALIDARG.
            let child: windows::Win32::Graphics::Direct3D12::ID3D12DeviceChild = resource.cast()?;
            let handle: HANDLE =
                device.CreateSharedHandle(&child, None, 0x1000_0000, PCWSTR::null())?;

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
            let context: ID3D11DeviceContext = context.expect("a Direct3D 11 context");

            let d3d11_1: ID3D11Device1 = d3d11.cast()?;
            let texture: ID3D11Texture2D = d3d11_1.OpenSharedResource1(handle)?;

            let mut rtv_desc = D3D11_RENDER_TARGET_VIEW_DESC::default();
            rtv_desc.Format = DXGI_FORMAT_B8G8R8A8_UNORM;
            rtv_desc.ViewDimension = D3D11_RTV_DIMENSION_TEXTURE2D;
            let mut view = None;
            d3d11.CreateRenderTargetView(&texture, Some(&rtv_desc), Some(&mut view))?;
            let view: ID3D11RenderTargetView = view.expect("a render target view");

            let mut shared_desc = D3D11_TEXTURE2D_DESC::default();
            texture.GetDesc(&mut shared_desc);

            let shared = Self {
                _device: device,
                _resource: resource,
                handle,
                width,
                height,
                device: d3d11,
                context,
                texture,
                view,
                desc: shared_desc,
            };
            shared.clear(GREEN)?;
            Ok(shared)
        }
    }

    /// The NT handle, as the integer `RenderImage::kitab_from_shared_texture` takes.
    pub fn handle(&self) -> u64 {
        self.handle.0 as usize as u64
    }

    pub fn size(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    /// Clear through Direct3D 11 (the writer in the D17 gate).
    pub fn clear(&self, rgba: [f32; 4]) -> Result<()> {
        unsafe {
            self.context.ClearRenderTargetView(&self.view, &rgba);
            self.context.Flush();
        }
        Ok(())
    }

    /// Copy the texture to a staging texture and map it: the bytes the producer
    /// wrote, before GPUI samples anything.
    pub fn read_back(&self) -> Result<Vec<u8>> {
        unsafe {
            let staging_desc = D3D11_TEXTURE2D_DESC {
                Width: self.width,
                Height: self.height,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Usage: D3D11_USAGE_STAGING,
                BindFlags: 0,
                CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                MiscFlags: 0,
            };
            let _ = self.desc;
            let mut staging = None;
            self.device
                .CreateTexture2D(&staging_desc, None, Some(&mut staging))?;
            let staging: ID3D11Texture2D = staging.expect("a staging texture");
            self.context.CopyResource(&staging, &self.texture);
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            self.context
                .Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))?;
            let row = (self.width * 4) as usize;
            let mut bytes = Vec::with_capacity(row * self.height as usize);
            for y in 0..self.height as usize {
                let src = (mapped.pData as *const u8).add(y * mapped.RowPitch as usize);
                bytes.extend_from_slice(std::slice::from_raw_parts(src, row));
            }
            self.context.Unmap(&staging, 0);
            Ok(bytes)
        }
    }
}

/// A 4-byte pixel (BGRA) from a row-major buffer.
pub fn pixel_at(bytes: &[u8], width: u32, x: u32, y: u32) -> [u8; 4] {
    let index = ((y * width + x) * 4) as usize;
    [
        bytes[index],
        bytes[index + 1],
        bytes[index + 2],
        bytes[index + 3],
    ]
}

/// Whether a BGRA pixel is the green we cleared to (not a near-black or
/// half-blended value: the point is that the sample came through).
pub fn is_green(pixel: [u8; 4]) -> bool {
    pixel[1] > 200 && pixel[0] < 60 && pixel[2] < 60
}

/// Unused on purpose: `c_void` keeps the `HANDLE` cast above honest.
#[allow(dead_code)]
fn _assert_handle_layout(_: *mut c_void) {}
