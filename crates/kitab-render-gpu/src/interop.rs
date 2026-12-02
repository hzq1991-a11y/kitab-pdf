//! A page texture that Direct3D 12 and the window's Direct3D 11 can both see.
//!
//! This is the producer half of the gate measured in `pdf/spike/gpu-interop`
//! (decisions D17) and consumed by the patched gpui (D18): the texture is
//! created **on wgpu's own Direct3D 12 device** — a texture from another device
//! could not be wrapped — with `SHARED | ALLOW_UNORDERED_ACCESS |
//! ALLOW_SIMULTANEOUS_ACCESS`, exported as an NT handle, then handed back to
//! wgpu with `Device::create_texture_from_hal`.
//!
//! Why `ALLOW_SIMULTANEOUS_ACCESS`: the consumer is Direct3D 11 (gpui), which
//! has no resource barriers, so the resource must stay usable wherever the
//! Direct3D 12 side leaves it.
//!
//! Why not let wgpu create it: `wgpu::TextureDescriptor` has no sharing flags,
//! so the resource has to be created by hand on the raw `ID3D12Device` that
//! `wgpu_hal` keeps (and is happy to lend, via `Device::raw_device`).

use anyhow::{Context as _, Result};
use vello::wgpu;

use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::Graphics::Direct3D12::{
    D3D12_HEAP_FLAG_SHARED, D3D12_HEAP_PROPERTIES, D3D12_HEAP_TYPE_DEFAULT, D3D12_RESOURCE_DESC,
    D3D12_RESOURCE_DIMENSION_TEXTURE2D, D3D12_RESOURCE_STATE_COMMON, D3D12_TEXTURE_LAYOUT_UNKNOWN,
    ID3D12DeviceChild, ID3D12Resource,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_SAMPLE_DESC};
use windows::core::{Interface, PCWSTR};

/// `GENERIC_ALL`, as D17 found the hard way: anything else is `E_INVALIDARG`.
const KITAB_SHARED_ACCESS: u32 = 0x1000_0000;

/// What a page texture holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SharedFormat {
    /// Four channels, what vello renders into.
    Rgba8,
    /// One channel of coverage, for a page that is ink on paper: the window
    /// tints it, so the page costs a quarter of the memory (D23).
    R8,
}

impl SharedFormat {
    fn dxgi(self) -> windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT {
        match self {
            Self::Rgba8 => DXGI_FORMAT_R8G8B8A8_UNORM,
            Self::R8 => windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_R8_UNORM,
        }
    }

    fn wgpu(self) -> wgpu::TextureFormat {
        match self {
            Self::Rgba8 => wgpu::TextureFormat::Rgba8Unorm,
            Self::R8 => wgpu::TextureFormat::R8Unorm,
        }
    }

    /// vello writes through a storage binding, which R8 cannot do; the mask is
    /// written by a render pass instead.
    fn d3d12_flags(self) -> windows::Win32::Graphics::Direct3D12::D3D12_RESOURCE_FLAGS {
        use windows::Win32::Graphics::Direct3D12::{
            D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET, D3D12_RESOURCE_FLAG_ALLOW_SIMULTANEOUS_ACCESS,
            D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
        };
        match self {
            Self::Rgba8 => {
                D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS
                    | D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET
                    | D3D12_RESOURCE_FLAG_ALLOW_SIMULTANEOUS_ACCESS
            }
            Self::R8 => {
                D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET
                    | D3D12_RESOURCE_FLAG_ALLOW_SIMULTANEOUS_ACCESS
            }
        }
    }

    fn wgpu_usage(self) -> wgpu::TextureUsages {
        use wgpu::TextureUsages as U;
        match self {
            Self::Rgba8 => {
                // RENDER_ATTACHMENT is for the chunk copy pass (D26): a page too
                // big for one vello scene is drawn in pieces and put together
                // with a plain render pass.
                U::STORAGE_BINDING
                    | U::TEXTURE_BINDING
                    | U::RENDER_ATTACHMENT
                    | U::COPY_SRC
                    | U::COPY_DST
            }
            Self::R8 => U::RENDER_ATTACHMENT | U::TEXTURE_BINDING | U::COPY_SRC | U::COPY_DST,
        }
    }
}

/// A page-sized texture the window can sample in place.
pub struct SharedTexture {
    /// The wgpu side: what vello renders into and what a readback copies from.
    pub texture: wgpu::Texture,
    /// The NT handle the window opens (`ID3D11Device1::OpenSharedResource1`).
    pub handle: u64,
    pub width: u32,
    pub height: u32,
    /// Held so the resource outlives every view of it.
    _resource: ID3D12Resource,
}

impl Drop for SharedTexture {
    fn drop(&mut self) {
        // `CreateSharedHandle` returns an NT handle that *owns a reference to the
        // allocation*. Leaving it open keeps the whole page texture in video
        // memory after both devices have let go, which is why zooming and paging
        // around left memory high even though `evict_old_pages` said the budget
        // was met (D28): the eviction freed the resource object, not its bytes.
        //
        // A page the window has already painted is unaffected: its Direct3D 11
        // texture holds its own reference. One the window has *not* opened yet
        // cannot be opened after this, so the paint misses and the reader asks
        // for it again (`EVICT_GRACE` keeps that to the rare forced eviction).
        unsafe {
            let _ = CloseHandle(HANDLE(self.handle as usize as *mut std::ffi::c_void));
        }
    }
}

/// Create a page texture on `device`, shared with the window's Direct3D 11.
pub fn create_shared_texture(
    device: &wgpu::Device,
    width: u32,
    height: u32,
) -> Result<SharedTexture> {
    create_shared_texture_with(device, width, height, SharedFormat::Rgba8)
}

/// As [`create_shared_texture`], with the format chosen.
pub fn create_shared_texture_with(
    device: &wgpu::Device,
    width: u32,
    height: u32,
    format: SharedFormat,
) -> Result<SharedTexture> {
    let hal = unsafe { device.as_hal::<wgpu::hal::api::Dx12>() }
        .context("the renderer's device is not Direct3D 12")?;
    let raw = hal.raw_device();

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
        Format: format.dxgi(),
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Layout: D3D12_TEXTURE_LAYOUT_UNKNOWN,
        // ALLOW_UNORDERED_ACCESS is vello's (it renders through a storage
        // binding). ALLOW_RENDER_TARGET is *not* used by vello, but a Direct3D
        // 11 device cannot open a resource that only has the unordered-access
        // flag: `OpenSharedResource1` answers E_INVALIDARG. With the render
        // target flag next to it, the same resource opens fine
        // (`kitab-gpu-selftest --bin open_probe` walks every combination).
        Flags: format.d3d12_flags(),
    };
    let mut resource: Option<ID3D12Resource> = None;
    unsafe {
        raw.CreateCommittedResource(
            &heap,
            D3D12_HEAP_FLAG_SHARED,
            &desc,
            D3D12_RESOURCE_STATE_COMMON,
            None,
            &mut resource,
        )
    }
    .context("creating the shared Direct3D 12 texture")?;
    let resource = resource.context("CreateCommittedResource returned no texture")?;

    // D17: the object must be an ID3D12DeviceChild, or CreateSharedHandle says
    // E_INVALIDARG.
    let child: ID3D12DeviceChild = resource.cast().context("casting to ID3D12DeviceChild")?;
    let handle: HANDLE =
        unsafe { raw.CreateSharedHandle(&child, None, KITAB_SHARED_ACCESS, PCWSTR::null()) }
            .context("CreateSharedHandle")?;
    let handle = handle.0 as usize as u64;

    // Wrap the same resource for wgpu, then adopt it as a wgpu texture.
    let hal_texture = unsafe {
        wgpu::hal::dx12::Device::texture_from_raw(
            resource.clone(),
            format.wgpu(),
            wgpu::TextureDimension::D2,
            wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
            1,
            1,
        )
    };
    let wgpu_desc = wgpu::TextureDescriptor {
        label: Some("kitab page (shared with the window)"),
        size: wgpu::Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: format.wgpu(),
        usage: format.wgpu_usage(),
        view_formats: &[],
    };
    let texture = unsafe {
        device.create_texture_from_hal::<wgpu::hal::api::Dx12>(
            hal_texture,
            &wgpu_desc,
            wgpu::TextureUses::UNINITIALIZED,
        )
    };

    Ok(SharedTexture {
        texture,
        handle,
        width,
        height,
        _resource: resource,
    })
}
