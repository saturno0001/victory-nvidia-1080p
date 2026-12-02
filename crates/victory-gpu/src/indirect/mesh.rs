//! Groups mesh dispatches that differ in a small set of root constants.

use std::sync::Mutex;

use victory_shader::{RootType, emit::USER_ROOT_SRV_INDEX};
use windows::{Win32::Graphics::Direct3D12::*, core::Interface};

use crate::pipeline::host::HostPipeline;

// HostShader rounds the user-data block up to a whole constant register.
const MESH_WORDS: usize = 20;
const PIXEL_WORDS: usize = 12;
const TABLE_PARAM: u32 = 1;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Layout {
    Indexed,
    FixedTable,
}

impl Layout {
    fn mesh_words(self) -> usize {
        match self {
            Self::Indexed => MESH_WORDS,
            Self::FixedTable => 16,
        }
    }

    fn pixel_param(self) -> u32 {
        match self {
            Self::Indexed => 1,
            Self::FixedTable => 2,
        }
    }

    // Both signatures consume five words from the same clamped record.
    fn third_mesh_word(self) -> usize {
        match self {
            Self::Indexed => 17,
            Self::FixedTable => 15,
        }
    }
}

/// Match a known mesh and pixel pair and verify the live root layout.
pub(crate) fn signature(p: &HostPipeline) -> Option<(ID3D12CommandSignature, Layout)> {
    let indexed = crate::asked_for!("VICTORY_PACKED_MESH_INDIRECT");
    let fixed_table = crate::asked_for!("VICTORY_PACKED_MESH_FIXED_TABLE");
    if !indexed && !fixed_table {
        return None;
    }
    let [mesh, pixel] = p.stages.as_slice() else { return None };
    let layout = match (mesh.shader.hash.as_str(), pixel.shader.hash.as_str()) {
        ("3a087a87f2a2ad3c", "89069e131eabee03")
            if indexed
                && mesh.root_srvs.is_empty()
                && mesh.translated().host.user_data.iter().any(|u| {
                    u.index == 17 && u.root == RootType::Other(USER_ROOT_SRV_INDEX)
                }) => Layout::Indexed,
        ("45f081396c2c59ba", "59b1ba494f18c894")
            if fixed_table
                && crate::pipeline::host::bounded_root_srvs()
                && matches!(mesh.root_srvs.as_slice(), [(slot, TABLE_PARAM)] if *slot < 64) =>
                    Layout::FixedTable,
        _ => return None,
    };
    if !p.mesh
        || p.slots != 0
        || mesh.user_data != Some((0, layout.mesh_words() as u32))
        || pixel.user_data != Some((layout.pixel_param(), PIXEL_WORDS as u32))
        || !pixel.root_srvs.is_empty()
        || p.stages.iter().any(|s| {
            s.translated().stores
                || s.shader.ambient.is_some()
                || !s.root_cbvs.is_empty()
                || !s.root_uavs.is_empty()
        })
    {
        return None;
    }
    // Keep signatures and their roots live past submission. Cache a failed
    // creation too, so the title uses its regular path without retrying.
    type Saved = (ID3D12RootSignature, Layout, Option<ID3D12CommandSignature>);
    static MADE: Mutex<Vec<Saved>> = Mutex::new(Vec::new());
    let mut made = MADE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((_, _, signature)) = made.iter().find(|(root, saved, _)| *root == p.root && *saved == layout) {
        return signature.clone().map(|signature| (signature, layout));
    }
    let constant = |param, offset, words| D3D12_INDIRECT_ARGUMENT_DESC {
        Type: D3D12_INDIRECT_ARGUMENT_TYPE_CONSTANT,
        Anonymous: D3D12_INDIRECT_ARGUMENT_DESC_0 {
            Constant: D3D12_INDIRECT_ARGUMENT_DESC_0_1 {
                RootParameterIndex: param,
                DestOffsetIn32BitValues: offset,
                Num32BitValuesToSet: words,
            },
        },
    };
    let arguments = [
        constant(0, 9, 1),
        constant(0, 13, 1),
        constant(0, layout.third_mesh_word() as u32, 1),
        constant(layout.pixel_param(), 9, 2),
        D3D12_INDIRECT_ARGUMENT_DESC {
            Type: D3D12_INDIRECT_ARGUMENT_TYPE_DISPATCH_MESH,
            ..Default::default()
        },
    ];
    let desc = D3D12_COMMAND_SIGNATURE_DESC {
        ByteStride: super::batch::SLOT,
        NumArgumentDescs: arguments.len() as u32,
        pArgumentDescs: arguments.as_ptr(),
        NodeMask: 0,
    };
    let mut signature = None;
    // SAFETY: the arguments describe parameters of the verified root.
    if let Err(error) = unsafe {
        crate::host::host()?.device.CreateCommandSignature(&desc, &p.root, &mut signature)
    } {
        tracing::warn!(%error, "packed mesh command signature refused; using individual draws");
    }
    if signature.is_some() {
        tracing::info!(?layout, "packed mesh command signature created");
    }
    made.push((p.root.clone(), layout, signature.clone()));
    signature.map(|signature| (signature, layout))
}

#[derive(Clone, PartialEq, Eq)]
pub(crate) struct Constants {
    layout: Layout,
    mesh: [u32; MESH_WORDS],
    pixel: [u32; PIXEL_WORDS],
    srv_table: Option<u64>,
}

impl Constants {
    pub(crate) fn new(layout: Layout) -> Self {
        Self { layout, mesh: [0; MESH_WORDS], pixel: [0; PIXEL_WORDS], srv_table: None }
    }

    pub(crate) fn capture(&mut self, param: u32, values: &[u32]) {
        match param {
            0 => self.mesh[..self.layout.mesh_words()].copy_from_slice(values),
            param if param == self.layout.pixel_param() => self.pixel.copy_from_slice(values),
            _ => unreachable!("verified packed mesh layout"),
        }
    }

    pub(crate) fn capture_table(&mut self, param: u32, handle: u64) -> bool {
        if self.layout != Layout::FixedTable || param != TABLE_PARAM {
            return false;
        }
        self.srv_table = Some(handle);
        true
    }

    pub(crate) fn packed(&self) -> [u32; 5] {
        [self.mesh[9], self.mesh[13], self.mesh[self.layout.third_mesh_word()], self.pixel[9], self.pixel[10]]
    }

    fn invariant(&self) -> Self {
        let mut key = self.clone();
        key.mesh[9] = 0;
        key.mesh[13] = 0;
        key.mesh[self.layout.third_mesh_word()] = 0;
        key.pixel[9..11].fill(0);
        key
    }

    fn bind(&self, list: &ID3D12GraphicsCommandList) {
        // SAFETY: the run owns the graphics root layout validated by signature.
        unsafe {
            list.SetGraphicsRoot32BitConstants(0, self.layout.mesh_words() as u32, self.mesh.as_ptr().cast(), 0);
            list.SetGraphicsRoot32BitConstants(self.layout.pixel_param(), self.pixel.len() as u32, self.pixel.as_ptr().cast(), 0);
        }
    }
}

pub(crate) struct Run {
    signature: ID3D12CommandSignature,
    buffer: ID3D12Resource,
    pipeline: usize,
    at: u64,
    count: u32,
    invariant: Constants,
    last: Constants,
}

impl Run {
    pub(crate) fn new(
        signature: ID3D12CommandSignature,
        buffer: ID3D12Resource,
        pipeline: usize,
        at: u64,
        constants: Constants,
    ) -> Self {
        Self { signature, buffer, pipeline, at, count: 1, invariant: constants.invariant(), last: constants }
    }

    /// The host graphics state has not changed since the last record,
    /// apart from the captured constants.
    pub(crate) fn append(&mut self, next: &Self) -> bool {
        if self.pipeline != next.pipeline
            || self.signature.as_raw() != next.signature.as_raw()
            || self.buffer.as_raw() != next.buffer.as_raw()
            || self.at + u64::from(self.count) * u64::from(super::batch::SLOT) != next.at
            || self.invariant != next.invariant
        {
            return false;
        }
        self.count += 1;
        self.last = next.last.clone();
        true
    }

    pub(crate) fn record(self, host_list: &crate::host::HostList) {
        let list = &host_list.list;
        #[cfg(feature = "diagnostics")]
        host_list.note_op(|| format!("indirect packed mesh count {}", self.count));
        if let Some(ptr) = self.invariant.srv_table {
            // SAFETY: the list retains the descriptor and its shader resource.
            unsafe { list.SetGraphicsRootDescriptorTable(TABLE_PARAM, D3D12_GPU_DESCRIPTOR_HANDLE { ptr }) };
        }
        self.invariant.bind(list);
        // SAFETY: the batch plumbed these contiguous scratch records
        // through the clamp and transitioned them to INDIRECT_ARGUMENT.
        unsafe { list.ExecuteIndirect(&self.signature, self.count, &self.buffer, self.at, None, 0) };
        // ExecuteIndirect clears the root words it sets. Keep the
        // same post-draw root state as in the individual draws.
        self.last.bind(list);
        #[cfg(feature = "diagnostics")]
        {
            use crate::copystat::{C, add};
            add(C::PackedMeshRuns, 1);
            add(C::PackedMeshSaved, u64::from(self.count - 1));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fixed_table_mesh_payload_preserves_invariant_bindings() {
        let mut mesh = [0; 16];
        mesh[3] = 123;
        mesh[9] = 9;
        mesh[13] = 13;
        mesh[15] = 15;
        let mut pixel = [0; 12];
        pixel[9] = 29;
        pixel[10] = 30;
        let mut first = Constants::new(Layout::FixedTable);
        first.capture(0, &mesh);
        first.capture(2, &pixel);
        assert!(first.capture_table(1, 0x1000));
        assert!(!first.capture_table(2, 0x2000));
        assert_eq!(first.packed(), [9, 13, 15, 29, 30]);

        mesh[9] += 100;
        pixel[9] += 100;
        let mut next = Constants::new(Layout::FixedTable);
        next.capture(0, &mesh);
        next.capture(2, &pixel);
        assert!(next.capture_table(1, 0x1000));
        assert!(first.invariant() == next.invariant());
        next.capture_table(1, 0x3000);
        assert!(first.invariant() != next.invariant());
        next.capture_table(1, 0x1000);
        mesh[3] += 1;
        next.capture(0, &mesh);
        assert!(first.invariant() != next.invariant());

        let mut indexed = Constants::new(Layout::Indexed);
        let mut indexed_mesh = [0; 20];
        indexed_mesh[17] = 17;
        indexed.capture(0, &indexed_mesh);
        indexed.capture(1, &pixel);
        assert!(!indexed.capture_table(1, 0x1000));
        assert_eq!(indexed.packed(), [0, 0, 17, 129, 30]);
    }
}
