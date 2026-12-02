//! Texture-only UAV ordering from the title's enhanced barrier API.

use windows::Win32::Graphics::Direct3D12::{
    D3D12_BARRIER_ACCESS_UNORDERED_ACCESS, D3D12_BARRIER_LAYOUT_COMPUTE_QUEUE_UNORDERED_ACCESS,
    D3D12_BARRIER_LAYOUT_DIRECT_QUEUE_UNORDERED_ACCESS, D3D12_BARRIER_LAYOUT_UNORDERED_ACCESS,
    D3D12_BARRIER_SYNC_ALL_SHADING, D3D12_BARRIER_SYNC_COMPUTE_SHADING,
    D3D12_BARRIER_SYNC_NON_PIXEL_SHADING, D3D12_BARRIER_SYNC_PIXEL_SHADING, D3D12_BARRIER_SYNC_VERTEX_SHADING,
    D3D12_BARRIER_TYPE_TEXTURE, D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS, D3D12_TEXTURE_BARRIER,
};

use super::super::MAX_TEXTURE_UAV_BARRIERS as MAX;

#[cfg(feature = "diagnostics")]
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

#[cfg(feature = "diagnostics")]
static SHAPE_MATCHES: AtomicU64 = AtomicU64::new(0);

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct TextureBarrier {
    sync_before: u32,
    sync_after: u32,
    access_before: u32,
    access_after: u32,
    layout_before: u32,
    layout_after: u32,
    texture: u64,
    subresources: [u32; 6],
    flags: u32,
    _padding: u32,
}

const _: () = assert!(size_of::<TextureBarrier>() == size_of::<D3D12_TEXTURE_BARRIER>());

impl TextureBarrier {
    fn is_uav_order(self) -> bool {
        const UAV: u32 = D3D12_BARRIER_ACCESS_UNORDERED_ACCESS.0 as u32;
        const SHADING: u32 = (D3D12_BARRIER_SYNC_ALL_SHADING.0 | D3D12_BARRIER_SYNC_COMPUTE_SHADING.0
            | D3D12_BARRIER_SYNC_NON_PIXEL_SHADING.0 | D3D12_BARRIER_SYNC_PIXEL_SHADING.0
            | D3D12_BARRIER_SYNC_VERTEX_SHADING.0) as u32;
        let layout = self.layout_before as i32;
        self.access_before == UAV && self.access_after == UAV
            && self.layout_before == self.layout_after
            && [D3D12_BARRIER_LAYOUT_UNORDERED_ACCESS.0, D3D12_BARRIER_LAYOUT_DIRECT_QUEUE_UNORDERED_ACCESS.0,
                D3D12_BARRIER_LAYOUT_COMPUTE_QUEUE_UNORDERED_ACCESS.0].contains(&layout)
            && self.sync_before != 0 && self.sync_after != 0
            && (self.sync_before | self.sync_after) & !SHADING == 0
            && self.flags == 0 && self.texture >= 0x10000 && self.texture & 7 == 0
    }
}

/// Copies the identity of each existing host texture without retaining title pointers in the stream.
pub(super) fn args(groups: *const u8) -> Option<([u64; 1 + 2 * MAX], usize)> {
    let mut header = [0u8; 16];
    if !crate::host::read_into(groups, &mut header) {
        return None;
    }
    let kind = u32::from_le_bytes(header[..4].try_into().ok()?);
    let count = u32::from_le_bytes(header[4..8].try_into().ok()?) as usize;
    let records = u64::from_le_bytes(header[8..].try_into().ok()?);
    if kind != D3D12_BARRIER_TYPE_TEXTURE.0 as u32 || !(1..=MAX).contains(&count) || records < 0x10000 {
        return None;
    }
    let mut storage = [TextureBarrier::default(); MAX];
    let records_to_read = &mut storage[..count];
    // SAFETY: every field is integer data, with explicit padding, and this is a writable slice of its full size.
    let bytes = unsafe {
        std::slice::from_raw_parts_mut(records_to_read.as_mut_ptr().cast::<u8>(), size_of_val(records_to_read))
    };
    if !crate::host::read_into(records as *const u8, bytes) || !records_to_read.iter().all(|b| b.is_uav_order()) {
        return None;
    }
    #[cfg(feature = "diagnostics")]
    SHAPE_MATCHES.fetch_add(1, Relaxed);
    let mut words = [0; 1 + 2 * MAX];
    words[0] = 1; // Number of title groups: this path accepts one texture group.
    let len = 1 + 2 * count;
    for (record, key) in records_to_read.iter().zip(words[1..len].chunks_exact_mut(2)) {
        let title = record.texture as crate::object::This;
        if !crate::resource::is_resource(title) {
            return None;
        }
        let texture = crate::resource::peek_copy(title)?;
        if texture.flags() & D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS.0 as u32 == 0 {
            return None;
        }
        key[0] = std::sync::Arc::as_ptr(&texture) as u64;
        key[1] = texture.serial;
    }
    Some((words, len))
}

#[cfg(feature = "diagnostics")]
pub(super) fn take_shape_matches() -> u64 {
    SHAPE_MATCHES.swap(0, Relaxed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scoped_texture_wait_requires_valid_uav_order() {
        let uav = TextureBarrier {
            sync_before: 0x1000,
            sync_after: 0x1000,
            access_before: 0x10,
            access_after: 0x10,
            layout_before: 3,
            layout_after: 3,
            texture: 0x10000,
            ..Default::default()
        };
        assert!(uav.is_uav_order());
        for other in [
            TextureBarrier { access_after: 0x80, ..uav },
            TextureBarrier { layout_before: 6, ..uav },
            TextureBarrier { flags: 1, ..uav },
            TextureBarrier { sync_after: 0x80000000, ..uav },
            TextureBarrier { sync_before: 0, ..uav },
            TextureBarrier { texture: 0, ..uav },
        ] {
            assert!(!other.is_uav_order());
        }
    }
}
