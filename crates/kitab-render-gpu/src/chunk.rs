//! Bounded scratch textures for recursive whole-page rendering.
//!
//! A texture is leased to one in-flight chunk and becomes reusable only after
//! that chunk's copy has been submitted on the same queue. Sizes are rounded up
//! to 64 pixels so the four quadrants a split produces can share one texture;
//! the copy then takes only the leaf's own rectangle.

use std::collections::HashMap;

use vello::wgpu;

/// Diagnostics for the most recent whole-page chunk render.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ChunkRenderStats {
    /// Number of leaf rectangles drawn and copied into the final page.
    pub chunks: u32,
    /// Scratch allocations made during this request.
    pub allocations: u32,
    /// Leaf rectangles that reused a previous rectangle's scratch allocation.
    pub reuses: u32,
    /// Largest retained scratch allocation in this request, in bytes.
    pub peak_cached_bytes: u64,
    /// Time spent turning page items into vello scenes for the leaves.
    pub scene_us: u64,
    /// Time spent in vello's encoder/render submissions for the leaves.
    pub render_us: u64,
}

#[derive(Clone)]
pub(super) struct ChunkLease {
    pub texture: wgpu::Texture,
    pub view: wgpu::TextureView,
    /// The scratch's size, which is at least the leaf's and a multiple of 64.
    pub render_width: u32,
    pub render_height: u32,
    slot: Option<u64>,
}

struct Entry {
    texture: wgpu::Texture,
    view: wgpu::TextureView,
    width: u32,
    height: u32,
    in_use: bool,
    last_used: u64,
}

/// A request-local LRU of scratch textures, rounded up to 64-pixel steps.
#[derive(Default)]
pub(super) struct ChunkTextures {
    entries: HashMap<u64, Entry>,
    bytes: u64,
    clock: u64,
    next_slot: u64,
    pub stats: ChunkRenderStats,
}

impl ChunkTextures {
    const MAX_TEXTURES: usize = 6;
    const MAX_BYTES: u64 = 16 * 1024 * 1024;
    const STEP: u32 = 64;

    /// Round a leaf dimension up so neighbours from the same split share a
    /// texture. Rendering into the larger target is harmless: vello clears it
    /// white and the copy takes only the leaf's rectangle.
    fn bucket(size: u32) -> u32 {
        size.max(Self::STEP).div_ceil(Self::STEP) * Self::STEP
    }

    pub fn acquire(&mut self, device: &wgpu::Device, width: u32, height: u32) -> ChunkLease {
        let (width, height) = (Self::bucket(width), Self::bucket(height));
        self.clock = self.clock.wrapping_add(1);
        let cached = self.entries.iter().find_map(|(id, entry)| {
            (entry.width == width && entry.height == height && !entry.in_use).then_some(*id)
        });
        if let Some(id) = cached {
            let entry = self.entries.get_mut(&id).expect("slot still exists");
            entry.in_use = true;
            entry.last_used = self.clock;
            self.stats.reuses += 1;
            return ChunkLease {
                texture: entry.texture.clone(),
                view: entry.view.clone(),
                render_width: width,
                render_height: height,
                slot: Some(id),
            };
        }

        let bytes = u64::from(width) * u64::from(height) * 4;
        let cacheable = bytes <= Self::MAX_BYTES;
        if cacheable {
            while self.entries.len() >= Self::MAX_TEXTURES || self.bytes + bytes > Self::MAX_BYTES {
                let oldest = self
                    .entries
                    .iter()
                    .filter(|(_, entry)| !entry.in_use)
                    .min_by_key(|(_, entry)| entry.last_used)
                    .map(|(id, _)| *id);
                let Some(oldest) = oldest else {
                    break;
                };
                if let Some(entry) = self.entries.remove(&oldest) {
                    self.bytes -= u64::from(entry.width) * u64::from(entry.height) * 4;
                }
            }
        }

        let texture = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("kitab chunk scratch"),
            size: wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8Unorm,
            usage: wgpu::TextureUsages::STORAGE_BINDING | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        });
        let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
        self.stats.allocations += 1;
        let cached = cacheable
            && self.entries.len() < Self::MAX_TEXTURES
            && self.bytes + bytes <= Self::MAX_BYTES;
        let slot = if cached {
            let slot = self.next_slot;
            self.next_slot = self.next_slot.wrapping_add(1);
            self.entries.insert(
                slot,
                Entry {
                    texture: texture.clone(),
                    view: view.clone(),
                    width,
                    height,
                    in_use: true,
                    last_used: self.clock,
                },
            );
            self.bytes += bytes;
            self.stats.peak_cached_bytes = self.stats.peak_cached_bytes.max(self.bytes);
            Some(slot)
        } else {
            // Too large for the cache, or the in-flight batch holds every slot:
            // use once and release after its copy is submitted.
            None
        };
        ChunkLease {
            texture,
            view,
            render_width: width,
            render_height: height,
            slot,
        }
    }

    pub fn release(&mut self, lease: ChunkLease) {
        let Some(slot) = lease.slot else {
            return;
        };
        drop(lease);
        self.clock = self.clock.wrapping_add(1);
        if let Some(entry) = self.entries.get_mut(&slot) {
            entry.in_use = false;
            entry.last_used = self.clock;
        }
    }
}
