//! Optional clock capture for one known allocation shader and dispatch.

use std::{ffi::c_void, sync::OnceLock};
use windows::{Win32::Graphics::Direct3D12::*, core::Interface};

use crate::host::{Host, transition};

const HASH: &str = "14264103296aa43a";
const BASELINE_DXIL: &str = "7734480dc4f06384";
pub(crate) const GROUPS: [u32; 3] = [8, 8, 40];
const WORDS: usize = 8 * 8 * 40 * 2;
const BYTES: u64 = (WORDS * size_of::<u32>()) as u64;
const EXTENSION_SLOT: u32 = 7;
const REGISTER_SPACE: u32 = 500;
const OUTPUT_ROOT: u32 = 1;

pub(crate) struct Pipeline {
    pub(crate) root: ID3D12RootSignature,
    pub(crate) pso: ID3D12PipelineState,
}

type SetSlot = unsafe extern "C" fn(*mut c_void, u32, u32) -> i32;
type Supports = unsafe extern "C" fn(*mut c_void, u32, *mut bool) -> i32;

fn nvapi() -> Option<(SetSlot, Supports)> {
    static NVAPI: OnceLock<Option<(SetSlot, Supports)>> = OnceLock::new();
    *NVAPI.get_or_init(|| {
        use windows_sys::Win32::{
            Foundation::FreeLibrary,
            System::LibraryLoader::{GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW},
        };
        let name: Vec<_> = "nvapi64.dll".encode_utf16().chain([0]).collect();
        // SAFETY: resolve the NVIDIA driver from System32. Keep the module
        // loaded while any cached interface pointers can be used.
        unsafe {
            let module = LoadLibraryExW(name.as_ptr(), std::ptr::null_mut(), LOAD_LIBRARY_SEARCH_SYSTEM32);
            if module.is_null() {
                return None;
            }
            let functions = (|| {
                let query = GetProcAddress(module, c"nvapi_QueryInterface".as_ptr().cast())?;
                let query = std::mem::transmute::<_, unsafe extern "C" fn(u32) -> *const c_void>(query);
                let init = query(0x0150e828);
                let set = query(0x43d867c0);
                let supports = query(0x3dfacec8);
                if init.is_null() || set.is_null() || supports.is_null() {
                    return None;
                }
                let init = std::mem::transmute::<_, unsafe extern "C" fn() -> i32>(init);
                (init() == 0).then(|| (std::mem::transmute::<_, SetSlot>(set), std::mem::transmute::<_, Supports>(supports)))
            })();
            if functions.is_none() {
                FreeLibrary(module);
            }
            functions
        }
    })
}

pub(crate) fn pipeline(
    device: &ID3D12Device,
    hash: &str,
    baseline: &[u8],
    params: &[D3D12_ROOT_PARAMETER1],
    build_root: impl FnOnce(&[D3D12_ROOT_PARAMETER1]) -> windows::core::Result<ID3D12RootSignature>,
) -> Option<Pipeline> {
    if hash != HASH {
        return None;
    }
    let path = std::env::var_os("VICTORY_NV_CLOCK_SHADER")?;
    let original = blake3::hash(baseline).to_hex();
    let matches_root = matches!(params, [param] if param.ParameterType == D3D12_ROOT_PARAMETER_TYPE_32BIT_CONSTANTS
        // SAFETY: checked the union discriminant.
        && matches!(unsafe { param.Anonymous.Constants }, D3D12_ROOT_CONSTANTS {
            ShaderRegister: 0, RegisterSpace: 0, Num32BitValues: 8
        }));
    if &original[..16] != BASELINE_DXIL || !matches_root {
        tracing::warn!(original = &original[..16], matches_root, "allocation shader does not match the clock capture");
        return None;
    }
    let make = || -> Result<Pipeline, String> {
        let dxil = std::fs::read(path).map_err(|e| e.to_string())?;
        let (set_slot, supports) = nvapi().ok_or("NVAPI shader extensions are unavailable")?;
        let mut supported = false;
        // SAFETY: NV_EXTN_OP_GET_SPECIAL, and a live device for the output query.
        let status = unsafe { supports(device.as_raw(), 19, &mut supported) };
        if status != 0 || !supported {
            return Err(format!("NVAPI shader clock unsupported ({status})"));
        }
        let range = D3D12_DESCRIPTOR_RANGE1 {
            RangeType: D3D12_DESCRIPTOR_RANGE_TYPE_UAV,
            NumDescriptors: 1,
            BaseShaderRegister: EXTENSION_SLOT,
            RegisterSpace: REGISTER_SPACE,
            ..Default::default()
        };
        let root = build_root(&[
            params[0],
            D3D12_ROOT_PARAMETER1 {
                ParameterType: D3D12_ROOT_PARAMETER_TYPE_UAV,
                ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL,
                Anonymous: D3D12_ROOT_PARAMETER1_0 {
                    Descriptor: D3D12_ROOT_DESCRIPTOR1 {
                        ShaderRegister: 8,
                        RegisterSpace: REGISTER_SPACE,
                        ..Default::default()
                    },
                },
            },
            D3D12_ROOT_PARAMETER1 {
                ParameterType: D3D12_ROOT_PARAMETER_TYPE_DESCRIPTOR_TABLE,
                ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL,
                Anonymous: D3D12_ROOT_PARAMETER1_0 {
                    DescriptorTable: D3D12_ROOT_DESCRIPTOR_TABLE1 {
                        NumDescriptorRanges: 1,
                        pDescriptorRanges: &range,
                    },
                },
            },
        ]).map_err(|e| e.to_string())?;
        // SAFETY: the descriptor borrows the root and bytecode. The NVAPI
        // extension slot applies only on this thread and is cleared below.
        let (pso, cleared) = unsafe {
            let status = set_slot(device.as_raw(), EXTENSION_SLOT, REGISTER_SPACE);
            if status != 0 {
                return Err(format!("NVAPI rejected the clock slot ({status})"));
            }
            let pso = device.CreateComputePipelineState(&D3D12_COMPUTE_PIPELINE_STATE_DESC {
                pRootSignature: std::mem::transmute_copy(&root),
                CS: D3D12_SHADER_BYTECODE { pShaderBytecode: dxil.as_ptr().cast(), BytecodeLength: dxil.len() },
                ..Default::default()
            });
            (pso, set_slot(device.as_raw(), u32::MAX, 0))
        };
        if cleared != 0 {
            return Err(format!("NVAPI could not clear the clock slot ({cleared})"));
        }
        let pso = pso.map_err(|e| e.to_string())?;
        crate::host::name(&pso, || format!("allocation clock {HASH}"));
        tracing::info!(hash, "allocation shader clock ready");
        Ok(Pipeline { root, pso })
    };
    make().inspect_err(|error| tracing::warn!(%error, "allocation shader clock unavailable")).ok()
}

pub(crate) struct Sample {
    output: ID3D12Resource,
    readback: ID3D12Resource,
    frame: u64,
    pub(crate) index: Option<usize>,
    reported: bool,
}

impl Sample {
    pub(crate) fn new(host: &Host) -> Option<Self> {
        Some(Self {
            output: host.uav_buffer(BYTES)?,
            readback: host.read_back_buffer(BYTES)?,
            frame: crate::frame::current(),
            index: None,
            reported: false,
        })
    }

    pub(crate) fn bind(&self, list: &ID3D12GraphicsCommandList) {
        // SAFETY: the open list has the instrumented root signature bound.
        unsafe {
            list.ResourceBarrier(&[transition(&self.output, D3D12_RESOURCE_STATE_COMMON, D3D12_RESOURCE_STATE_UNORDERED_ACCESS)]);
            list.SetComputeRootUnorderedAccessView(OUTPUT_ROOT, self.output.GetGPUVirtualAddress());
        }
    }

    pub(crate) fn record_readback(&mut self, list: &ID3D12GraphicsCommandList, index: Option<usize>) {
        self.index = index;
        // SAFETY: the timer buffer is still in UAV state. Both buffers are
        // retained on the list until it is done and resets.
        unsafe {
            list.ResourceBarrier(&[transition(&self.output, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_COPY_SOURCE)]);
            list.CopyBufferRegion(&self.readback, 0, &self.output, 0, BYTES);
            list.ResourceBarrier(&[transition(&self.output, D3D12_RESOURCE_STATE_COPY_SOURCE, D3D12_RESOURCE_STATE_COMMON)]);
        }
    }

    pub(crate) fn report(&mut self, queue_ms: Option<f64>) {
        if self.reported {
            return;
        }
        self.reported = true;
        let mut data = std::ptr::null_mut();
        let range = D3D12_RANGE { Begin: 0, End: BYTES as usize };
        // SAFETY: the list fence has completed. The fixed readback size
        // equals WORDS u32s, and the mapped data is consumed before unmap.
        let span = unsafe {
            if self.readback.Map(0, Some(&range), Some(&mut data)).is_err() {
                return;
            }
            let span = clock_span_ns(std::slice::from_raw_parts(data.cast::<u32>(), WORDS));
            self.readback.Unmap(0, Some(&D3D12_RANGE { Begin: 0, End: 0 }));
            span
        };
        if let (Some(ns), Some(queue_ms)) = (span, queue_ms) {
            tracing::info!(frame = self.frame, shader_ms = ns as f64 / 1e6, queue_ms, groups = WORDS / 2, "paired allocation shader clock");
        } else {
            tracing::warn!(frame = self.frame, ?span, ?queue_ms, "incomplete allocation shader clock sample");
        }
    }
}

fn clock_span_ns(words: &[u32]) -> Option<u64> {
    let base = *words.first()?;
    let mut groups = words.chunks_exact(2);
    if !groups.remainder().is_empty() {
        return None;
    }
    let (mut first, mut last) = (0, 0);
    for group in &mut groups {
        let [start, end] = [group[0], group[1]];
        if (start == 0 && end == 0) || end.wrapping_sub(start) > 1_000_000_000 {
            return None;
        }
        first = first.min(start.wrapping_sub(base) as i32 as i64);
        last = last.max(end.wrapping_sub(base) as i32 as i64);
    }
    (last - first <= 1_000_000_000).then_some((last - first) as u64)
}

#[cfg(test)]
mod tests {
    use super::clock_span_ns;

    #[test]
    fn clock_accounts_for_wrap_and_out_of_order_groups() {
        assert_eq!(clock_span_ns(&[0x2, 0x10, 0xffff_fff0, 0x4]), Some(32));
        assert_eq!(clock_span_ns(&[30, 30, 20, 31]), Some(11));
    }

    #[test]
    fn clock_rejects_missing_or_invalid_timestamps() {
        assert_eq!(clock_span_ns(&[]), None);
        assert_eq!(clock_span_ns(&[10, 20, 30]), None);
        assert_eq!(clock_span_ns(&[10, 20, 0, 0]), None);
        assert_eq!(clock_span_ns(&[20, 10]), None);
    }
}
