//! GPU-written dispatches for compute shaders that reuse wave exchange memory.

use std::sync::{Mutex, OnceLock};

use victory_shader::{RootType, emit::USER_WAVE_SCRATCH_GRID};
use windows::Win32::Graphics::Direct3D12::*;

use super::{Clamp, SOURCE, make_from, record_clamp};
use crate::host::{HostList, host};
use crate::pipeline::host::HostPipeline;

pub(super) const COMMAND_OFFSET: u64 = 16;
pub(super) const COMMAND_BYTES: u32 = 36;
pub(crate) const WORKERS: u32 = 128;
// One clamp group charges the list's dispatch budget in record order.
const RECORDS_PER_PASS: u32 = 64;

#[derive(Clone, Copy)]
pub(super) struct Pack {
    pub(super) first: u32,
    pub(super) scratch_step: u32,
    pub(super) scratch_address: u64,
}

impl Pack {
    pub(super) fn constants(self) -> [u32; 4] {
        [
            self.first,
            self.scratch_step,
            self.scratch_address as u32,
            (self.scratch_address >> 32) as u32,
        ]
    }
}

pub(super) fn make_clamp(device: &ID3D12Device) -> windows::core::Result<Clamp> {
    make_from(
        device,
        &format!("#define WAVE_WORKERS {WORKERS}u\n{SOURCE}"),
    )
}

fn clamp() -> Option<&'static Clamp> {
    static CLAMP: OnceLock<Option<Clamp>> = OnceLock::new();
    CLAMP
        .get_or_init(|| {
            let device = &host()?.device;
            make_clamp(device)
                .inspect_err(|error| tracing::warn!(%error, "wave dispatch clamp refused"))
                .ok()
        })
        .as_ref()
}

/// Layout of a command produced by the clamp: four grid words, the exchange
/// UAV's address, then D3D12_DISPATCH_ARGUMENTS.
pub(super) fn make_signature(
    device: &ID3D12Device,
    root: &ID3D12RootSignature,
    grid: u32,
    first_word: u32,
    exchange: u32,
) -> windows::core::Result<ID3D12CommandSignature> {
    let arguments = [
        D3D12_INDIRECT_ARGUMENT_DESC {
            Type: D3D12_INDIRECT_ARGUMENT_TYPE_CONSTANT,
            Anonymous: D3D12_INDIRECT_ARGUMENT_DESC_0 {
                Constant: D3D12_INDIRECT_ARGUMENT_DESC_0_1 {
                    RootParameterIndex: grid,
                    DestOffsetIn32BitValues: first_word,
                    Num32BitValuesToSet: 4,
                },
            },
        },
        D3D12_INDIRECT_ARGUMENT_DESC {
            Type: D3D12_INDIRECT_ARGUMENT_TYPE_UNORDERED_ACCESS_VIEW,
            Anonymous: D3D12_INDIRECT_ARGUMENT_DESC_0 {
                UnorderedAccessView: D3D12_INDIRECT_ARGUMENT_DESC_0_4 {
                    RootParameterIndex: exchange,
                },
            },
        },
        D3D12_INDIRECT_ARGUMENT_DESC {
            Type: D3D12_INDIRECT_ARGUMENT_TYPE_DISPATCH,
            ..Default::default()
        },
    ];
    let desc = D3D12_COMMAND_SIGNATURE_DESC {
        ByteStride: COMMAND_BYTES,
        NumArgumentDescs: arguments.len() as u32,
        pArgumentDescs: arguments.as_ptr(),
        NodeMask: 0,
    };
    let mut signature = None;
    // SAFETY: the descriptor array and root signature live through creation.
    unsafe { device.CreateCommandSignature(&desc, root, &mut signature)? };
    signature.ok_or_else(windows::core::Error::empty)
}

#[derive(Clone, Copy)]
pub(crate) struct Grid {
    pub(crate) parameter: u32,
    pub(crate) first_word: u32,
}

impl Grid {
    pub(crate) fn for_pipeline(pipeline: &HostPipeline) -> Option<Self> {
        let stage = pipeline.stages.first().filter(|_| pipeline.compute)?;
        let (parameter, words) = stage.user_data?;
        let mut indices = [None; 4];
        for word in &stage.translated().host.user_data {
            if word.root == RootType::Other(USER_WAVE_SCRATCH_GRID) {
                *indices.get_mut(word.dword as usize)? = Some(word.index);
            }
        }
        let first_word = indices[0]?;
        if first_word.checked_add(4)? > words
            || indices != [0, 1, 2, 3].map(|offset| Some(first_word + offset))
        {
            return None;
        }
        Some(Self {
            parameter,
            first_word,
        })
    }

    fn signature(self, pipeline: &HostPipeline, exchange: u32) -> Option<ID3D12CommandSignature> {
        // The signature describes root arguments in increasing parameter order.
        if self.parameter >= exchange {
            return None;
        }
        type Cached = (ID3D12RootSignature, Option<ID3D12CommandSignature>);
        static SIGNATURES: Mutex<Vec<Cached>> = Mutex::new(Vec::new());
        let mut made = SIGNATURES.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((_, signature)) = made.iter().find(|(root, _)| *root == pipeline.root) {
            return signature.clone();
        }
        let signature = make_signature(
            &host()?.device,
            &pipeline.root,
            self.parameter,
            self.first_word,
            exchange,
        )
        .inspect_err(|error| tracing::warn!(%error, "wave dispatch command signature refused"))
        .ok();
        made.push((pipeline.root.clone(), signature.clone()));
        signature
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn record(
    clamp: &Clamp,
    list: &ID3D12GraphicsCommandList,
    dst: (&ID3D12Resource, D3D12_RESOURCE_STATES),
    budget: u64,
    src: (&ID3D12Resource, u64),
    count: Option<(&ID3D12Resource, u64)>,
    (stride, records): (u32, u32),
    pack: Pack,
) -> bool {
    if records == 0 || records > RECORDS_PER_PASS {
        return false;
    }
    record_clamp(
        clamp,
        list,
        dst,
        budget,
        src,
        count,
        (2, stride, records),
        false,
        Some(pack),
    )
}

/// Scratch buffers are reused between chunks, each of which has its own
/// GPU-written count. Every live record in a chunk gets a distinct UAV range.
pub(crate) struct Dispatch {
    clamp: &'static Clamp,
    commands: ID3D12Resource,
    signature: ID3D12CommandSignature,
    budget: u64,
    exchange_address: u64,
    exchange_stride: u32,
}

impl Dispatch {
    pub(crate) fn new(
        list: &HostList,
        pipeline: &HostPipeline,
        grid: Grid,
        exchange: u32,
        max: u32,
        exchange_stride: u32,
    ) -> Option<Self> {
        let space = max.min(RECORDS_PER_PASS);
        if space == 0 || !exchange_stride.is_multiple_of(16) {
            return None;
        }
        let clamp = clamp()?;
        let signature = grid.signature(pipeline, exchange)?;
        let budget = list.budget()?;
        let commands = list.indirect_scratch(COMMAND_OFFSET + u64::from(space * COMMAND_BYTES))?;
        let exchange_address = list.wave_scratch(u64::from(space) * u64::from(exchange_stride))?;
        Some(Self {
            clamp,
            commands,
            signature,
            budget,
            exchange_address,
            exchange_stride,
        })
    }

    /// The callback restores the title's compute state after each clamp.
    pub(crate) fn run(
        &self,
        list: &HostList,
        (src, offset): (&ID3D12Resource, u64),
        count: Option<(&ID3D12Resource, u64)>,
        stride: u32,
        max: u32,
        mut bind: impl FnMut() -> bool,
    ) -> bool {
        if super::validate_layout((2, stride, max), offset, count.map(|(_, at)| at)).is_none()
            || offset
                .checked_add(u64::from(max) * u64::from(stride))
                .is_none()
        {
            return false;
        }
        let mut first = 0;
        while first < max {
            let records = (max - first).min(RECORDS_PER_PASS);
            let at = offset + u64::from(first) * u64::from(stride);
            let pack = Pack {
                first,
                scratch_step: self.exchange_stride,
                scratch_address: self.exchange_address,
            };
            let before = list.indirect_state(&self.commands);
            if !record(
                self.clamp,
                &list.list,
                (&self.commands, before),
                self.budget,
                (src, at),
                count,
                (stride, records),
                pack,
            ) {
                return false;
            }
            list.indirect_readable(&self.commands);
            if !bind() {
                return false;
            }
            // SAFETY: the bound pipeline has the validated root signature. The
            // clamp wrote bounded records and a bounded count, held by the list.
            unsafe {
                list.list.ExecuteIndirect(
                    &self.signature,
                    records,
                    &self.commands,
                    COMMAND_OFFSET,
                    Some(&self.commands),
                    0,
                )
            };
            first += records;
        }
        true
    }
}
