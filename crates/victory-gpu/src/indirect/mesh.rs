//! Groups mesh dispatches that differ in a small set of root constants.

use std::sync::Mutex;

use victory_shader::{RootType, emit::USER_ROOT_SRV_INDEX};
use windows::{Win32::Graphics::Direct3D12::*, core::Interface};

use crate::pipeline::host::HostPipeline;

// HostShader rounds the user-data block up to a whole constant register.
const MESH_WORDS: usize = 20;
const PIXEL_WORDS: usize = 12;

pub(crate) fn enabled() -> bool {
    crate::asked_for!("VICTORY_PACKED_MESH_INDIRECT")
}

/// Root layout of the translated boat/terrain pipeline. The SRV that
/// used to be a descriptor table is now word 17 of the mesh constants.
pub(crate) fn signature(p: &HostPipeline) -> Option<ID3D12CommandSignature> {
    let [mesh, pixel] = p.stages.as_slice() else { return None };
    if !p.mesh
        || p.slots != 0
        || mesh.shader.hash != "3a087a87f2a2ad3c"
        || pixel.shader.hash != "89069e131eabee03"
        || mesh.user_data != Some((0, MESH_WORDS as u32))
        || pixel.user_data != Some((1, PIXEL_WORDS as u32))
        || p.stages.iter().any(|s| {
            s.translated().stores
                || s.shader.ambient.is_some()
                || !s.root_cbvs.is_empty()
                || !s.root_srvs.is_empty()
                || !s.root_uavs.is_empty()
        })
        || !mesh.translated().host.user_data.iter().any(|u| {
            u.index == 17 && u.root == RootType::Other(USER_ROOT_SRV_INDEX)
        })
    {
        return None;
    }
    // Keep signatures and their roots live past submission. Cache a failed
    // creation too, so the title uses its regular path without retrying.
    type Saved = (ID3D12RootSignature, Option<ID3D12CommandSignature>);
    static MADE: Mutex<Vec<Saved>> = Mutex::new(Vec::new());
    let mut made = MADE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((_, signature)) = made.iter().find(|(root, _)| *root == p.root) {
        return signature.clone();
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
        constant(0, 17, 1),
        constant(1, 9, 2),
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
        static FIRST: std::sync::Once = std::sync::Once::new();
        FIRST.call_once(|| tracing::info!("packed mesh command signature created"));
    }
    made.push((p.root.clone(), signature.clone()));
    signature
}

#[derive(Clone, Default, PartialEq, Eq)]
pub(crate) struct Constants {
    mesh: [u32; MESH_WORDS],
    pixel: [u32; PIXEL_WORDS],
}

impl Constants {
    pub(crate) fn capture(&mut self, param: u32, values: &[u32]) {
        match param {
            0 => self.mesh.copy_from_slice(values),
            1 => self.pixel.copy_from_slice(values),
            _ => unreachable!("verified packed mesh layout"),
        }
    }

    pub(crate) fn packed(&self) -> [u32; 5] {
        [self.mesh[9], self.mesh[13], self.mesh[17], self.pixel[9], self.pixel[10]]
    }

    fn invariant(&self) -> Self {
        let mut key = self.clone();
        key.mesh[9] = 0;
        key.mesh[13] = 0;
        key.mesh[17] = 0;
        key.pixel[9..11].fill(0);
        key
    }

    fn bind(&self, list: &ID3D12GraphicsCommandList) {
        // SAFETY: the run owns the graphics root layout validated by signature.
        unsafe {
            list.SetGraphicsRoot32BitConstants(0, self.mesh.len() as u32, self.mesh.as_ptr().cast(), 0);
            list.SetGraphicsRoot32BitConstants(1, self.pixel.len() as u32, self.pixel.as_ptr().cast(), 0);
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
