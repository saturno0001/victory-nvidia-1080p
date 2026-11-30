use super::State;
use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Direct3D::D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST;
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_SAMPLE_DESC};
use windows::core::{Interface, s};

const SOURCE: &str = r#"
#define ROOT "SRV(t0)" EXTRA
ByteAddressBuffer data : register(t0);
[RootSignature(ROOT)]
float4 vs(uint id : SV_VertexID) : SV_Position {
    return float4(id == 1 ? 3.0 : -1.0, id == 2 ? 3.0 : -1.0, 0.5, 1.0);
}
[RootSignature(ROOT)]
float4 ps() : SV_Target {
    uint word = data.Load(0);
    return float4(word == 1, word == 2, 0, 1);
}
"#;

fn pipeline(device: &ID3D12Device, extra: &str) -> (ID3D12RootSignature, ID3D12PipelineState) {
    let source = format!("#define EXTRA \"{extra}\"\n{SOURCE}");
    let compile = |entry, target| crate::host::compile(&source, entry, target).unwrap();
    let (vs, ps) = (compile(s!("vs"), s!("vs_5_1")), compile(s!("ps"), s!("ps_5_1")));
    let code = |bytes: &[u8]| D3D12_SHADER_BYTECODE {
        pShaderBytecode: bytes.as_ptr().cast(),
        BytecodeLength: bytes.len(),
    };
    // SAFETY: bytecode and root live through pipeline creation.
    unsafe {
        let root: ID3D12RootSignature = device.CreateRootSignature(0, &vs).unwrap();
        let mut desc = D3D12_GRAPHICS_PIPELINE_STATE_DESC {
            pRootSignature: std::mem::transmute_copy(&root),
            VS: code(&vs),
            PS: code(&ps),
            SampleMask: u32::MAX,
            RasterizerState: D3D12_RASTERIZER_DESC {
                FillMode: D3D12_FILL_MODE_SOLID,
                CullMode: D3D12_CULL_MODE_NONE,
                DepthClipEnable: true.into(),
                ..Default::default()
            },
            PrimitiveTopologyType: D3D12_PRIMITIVE_TOPOLOGY_TYPE_TRIANGLE,
            NumRenderTargets: 1,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            ..Default::default()
        };
        desc.BlendState.RenderTarget[0].RenderTargetWriteMask = D3D12_COLOR_WRITE_ENABLE_ALL.0 as u8;
        desc.RTVFormats[0] = DXGI_FORMAT_R8G8B8A8_UNORM;
        (root, device.CreateGraphicsPipelineState(&desc).unwrap())
    }
}

#[test]
fn graphics_root_srv_is_rebound_after_signature_changes_and_list_reset() {
    let host = crate::host::host().expect("a D3D12 device");
    let pso = [pipeline(&host.device, ""), pipeline(&host.device, ", RootConstants(num32BitConstants=1, b0)")];
    let data = [host.shared_buffer(256).unwrap(), host.shared_buffer(256).unwrap()];
    let list = host.new_list().unwrap();
    let mut state = State::default();
    // SAFETY: resources and targets from this device stay live through the
    // blocking test submissions and their readback.
    unsafe {
        data[0].1.cast::<u32>().write(1);
        data[1].1.cast::<u32>().write(2);
        let address = data.each_ref().map(|(buffer, _)| buffer.GetGPUVirtualAddress());
        assert_ne!(pso[0].0.as_raw(), pso[1].0.as_raw());

        for runs in [[(0, 0), (0, 1), (1, 1), (0, 1)], [(0, 1), (0, 1), (1, 1), (0, 0)]] {
            for sweep in [false, true] {
                assert!(state.first_stride_use(&list, address[0], sweep));
                assert!(!state.first_stride_use(&list, address[0], sweep));
                assert!(state.first_stride_use(&list, address[1], sweep));
                assert!(!state.first_stride_use(&list, address[0], sweep));
            }
            let desc = D3D12_RESOURCE_DESC {
                Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
                Width: runs.len() as u64,
                Height: 1,
                DepthOrArraySize: 1,
                MipLevels: 1,
                Format: DXGI_FORMAT_R8G8B8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Flags: D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET,
                ..Default::default()
            };
            let mut target = None;
            host.device.CreateCommittedResource(
                &D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() },
                D3D12_HEAP_FLAG_NONE,
                &desc,
                D3D12_RESOURCE_STATE_RENDER_TARGET,
                None,
                &mut target,
            ).unwrap();
            let target: ID3D12Resource = target.unwrap();
            let cmds = &list.list;
            let rtv = host.rtv(Some(&target), None);
            cmds.OMSetRenderTargets(1, Some(&rtv), false, None);
            cmds.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            cmds.RSSetScissorRects(&[RECT { left: 0, top: 0, right: runs.len() as i32, bottom: 1 }]);
            cmds.ClearRenderTargetView(rtv, &[0.; 4], None);
            for (x, &(pipeline, color)) in runs.iter().enumerate() {
                let (root, selected_pso) = &pso[pipeline];
                if x == 1 {
                    state.bind_host_root(&list, true, &pso[1].0);
                }
                state.bind_host_root(&list, false, root);
                cmds.SetPipelineState(selected_pso);
                state.bind_host_srv(cmds, false, 0, address[color]);
                state.bind_host_srv(cmds, false, 0, address[color]);
                cmds.RSSetViewports(&[D3D12_VIEWPORT {
                    TopLeftX: x as f32,
                    Width: 1.,
                    Height: 1.,
                    MaxDepth: 1.,
                    ..Default::default()
                }]);
                cmds.DrawInstanced(3, 1, 0, 0);
            }
            cmds.ResourceBarrier(&[crate::host::transition(
                &target, D3D12_RESOURCE_STATE_RENDER_TARGET, D3D12_RESOURCE_STATE_COPY_SOURCE,
            )]);
            let (buffer, layout) = crate::capture::read_back(&host.device, cmds, &target).unwrap();
            list.close();
            host.execute(&[&list]);
            host.device.GetDeviceRemovedReason().unwrap();
            assert_eq!(host.log_messages(), None);
            let mut mapped = std::ptr::null_mut();
            buffer.Map(0, None, Some(&mut mapped)).unwrap();
            let start = mapped.cast::<u8>().add(layout.Offset as usize);
            let pixels: [[u8; 4]; 4] = start.cast::<[[u8; 4]; 4]>().read_unaligned();
            buffer.Unmap(0, None);
            let expected = runs.map(|(_, color)| [[255, 0, 0, 255], [0, 255, 0, 255]][color]);
            assert_eq!(pixels, expected);
            list.reset();
            state.replay(&list);
            assert_eq!(state.host_srvs[0], None);
        }
    }
}

fn compute_pipeline(device: &ID3D12Device, extra: &str) -> (ID3D12RootSignature, ID3D12PipelineState) {
    let source = format!(r#"
ByteAddressBuffer data : register(t0);
RWByteAddressBuffer output : register(u0);
cbuffer Args : register(b0) {{ uint byte_offset; }};
[RootSignature("SRV(t0), UAV(u0), RootConstants(num32BitConstants=1, b0){extra}")]
[numthreads(1, 1, 1)]
void main() {{ output.Store(byte_offset, data.Load(0)); }}
"#);
    let code = crate::host::compile(&source, s!("main"), s!("cs_5_1")).unwrap();
    // SAFETY: the bytecode and signature stay live through creation.
    unsafe {
        let root: ID3D12RootSignature = device.CreateRootSignature(0, &code).unwrap();
        let pipeline = device.CreateComputePipelineState(&D3D12_COMPUTE_PIPELINE_STATE_DESC {
            pRootSignature: std::mem::transmute_copy(&root),
            CS: D3D12_SHADER_BYTECODE { pShaderBytecode: code.as_ptr().cast(), BytecodeLength: code.len() },
            ..Default::default()
        }).unwrap();
        (root, pipeline)
    }
}

#[test]
fn compute_root_srv_reuses_bindings_and_rebinds_after_invalidation() {
    let host = crate::host::host().expect("a D3D12 device");
    let pipelines = [compute_pipeline(&host.device, ""), compute_pipeline(&host.device, ", RootConstants(num32BitConstants=1, b1)")];
    let data = [host.shared_buffer(256).unwrap(), host.shared_buffer(256).unwrap()];
    let output = host.uav_buffer(64).unwrap();
    let mut readback: Option<ID3D12Resource> = None;
    // SAFETY: the buffer description matches the output, with no UAV flag for readback memory.
    unsafe {
        host.device.CreateCommittedResource(
            &D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_READBACK, ..Default::default() },
            D3D12_HEAP_FLAG_NONE,
            &D3D12_RESOURCE_DESC { Flags: D3D12_RESOURCE_FLAG_NONE, ..output.GetDesc() },
            D3D12_RESOURCE_STATE_COPY_DEST,
            None,
            &mut readback,
        ).unwrap();
    }
    let readback = readback.unwrap();
    let list = host.new_list().unwrap();
    let mut state = State::default();
    let mut output_state = D3D12_RESOURCE_STATE_COMMON;
    // SAFETY: the buffers live through each blocking submission. Each dispatch writes a different dword.
    unsafe {
        data[0].1.cast::<u32>().write(17);
        data[1].1.cast::<u32>().write(29);
        let address = data.each_ref().map(|(b, _)| b.GetGPUVirtualAddress());
        for sequence in [[(0, 0), (0, 0), (1, 0), (0, 1)], [(0, 1), (0, 0), (0, 0), (1, 0)]] {
            let cmds = &list.list;
            cmds.ResourceBarrier(&[crate::host::transition(&output, output_state, D3D12_RESOURCE_STATE_UNORDERED_ACCESS)]);
            for (offset, &(index, color)) in sequence.iter().enumerate() {
                let (root, pipeline) = &pipelines[index];
                let changed = state.host_roots[1] != root.as_raw() as usize;
                state.bind_host_root(&list, true, root);
                if changed {
                    assert_eq!(state.host_srvs[1], None);
                }
                state.bind_host_srv(cmds, true, 0, address[color]);
                state.bind_host_srv(cmds, true, 0, address[color]);
                assert_eq!(state.host_srvs[1], Some((0, address[color])));
                cmds.SetPipelineState(pipeline);
                cmds.SetComputeRootUnorderedAccessView(1, output.GetGPUVirtualAddress());
                cmds.SetComputeRoot32BitConstant(2, (offset * 4) as u32, 0);
                cmds.Dispatch(1, 1, 1);
            }
            output_state = D3D12_RESOURCE_STATE_COPY_SOURCE;
            cmds.ResourceBarrier(&[crate::host::transition(&output, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, output_state)]);
            cmds.CopyBufferRegion(&readback, 0, &output, 0, 16);
            list.close();
            host.execute(&[&list]);
            host.device.GetDeviceRemovedReason().unwrap();
            assert_eq!(host.log_messages(), None);
            let mut mapped = std::ptr::null_mut();
            readback.Map(0, None, Some(&mut mapped)).unwrap();
            let words = mapped.cast::<[u32; 4]>().read();
            readback.Unmap(0, None);
            assert_eq!(words, sequence.map(|(_, index)| [17, 29][index]));
            list.reset();
            state.replay(&list);
            assert_eq!(state.host_srvs[1], None);
        }
    }
}

#[test]
#[ignore = "standalone D3D12 recording benchmark"]
fn measure_compute_root_srv_reuse() {
    const ROUNDS: u32 = 48;
    let host = crate::host::host().expect("a D3D12 device");
    let (root, _) = compute_pipeline(&host.device, "");
    let buffers = [host.shared_buffer(256).unwrap(), host.shared_buffer(256).unwrap()];
    let addresses = buffers.each_ref().map(|(buffer, _)| unsafe { buffer.GetGPUVirtualAddress() });
    let list = host.new_list().unwrap();
    let mut state = State::default();
    for (calls, repeated) in [(1677, 591), (2070, 717), (2151, 668)] {
        let distinct_runs = calls - repeated;
        let order: Vec<_> = (0..calls).map(|i| addresses[(i * distinct_runs / calls) % 2]).collect();
        assert_eq!(order.windows(2).filter(|pair| pair[0] == pair[1]).count(), repeated);
        let mut measure = |reuse| {
            let mut elapsed = std::time::Duration::ZERO;
            for _ in 0..ROUNDS {
                state.bind_host_root(&list, true, &root);
                let start = std::time::Instant::now();
                if reuse {
                    for &address in &order {
                        state.bind_host_srv(&list.list, true, 0, address);
                    }
                } else {
                    for &address in &order {
                        // SAFETY: an open list, compatible root and live buffer.
                        unsafe { list.list.SetComputeRootShaderResourceView(0, address) };
                    }
                }
                elapsed += start.elapsed();
                list.close();
                list.reset();
                state.replay(&list);
            }
            elapsed.as_secs_f64() * 1e6 / f64::from(ROUNDS)
        };
        measure(false);
        measure(true);
        for block in 0..9 {
            let (before, after) = if block % 2 == 0 {
                (measure(false), measure(true))
            } else {
                let after = measure(true);
                (measure(false), after)
            };
            println!("compute-root-srv,{calls},{repeated},{block},{before:.3},{after:.3}");
        }
    }
}
