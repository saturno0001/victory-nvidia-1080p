use crate::shadow::CardSpan;
use windows::Win32::Graphics::Direct3D12::*;

type Pipeline = (ID3D12RootSignature, ID3D12PipelineState);

pub(super) fn pipeline(device: &ID3D12Device) -> Option<&'static Pipeline> {
    if !crate::asked_for!("VICTORY_CARD_REHASH_BATCH") {
        return None;
    }
    static PIPELINE: std::sync::OnceLock<Option<Pipeline>> = std::sync::OnceLock::new();
    PIPELINE.get_or_init(|| match make(device) {
        Ok(pipeline) => {
            tracing::info!("batched buffer checksums compiled");
            Some(pipeline)
        }
        Err(error) => {
            tracing::warn!(%error, "batched buffer checksums unavailable, using individual runs");
            None
        }
    }).as_ref()
}

fn make(device: &ID3D12Device) -> windows::core::Result<Pipeline> {
    let shader = super::compile(
        &format!("#define VICTORY_REHASH_BATCH 1\n{}", super::CARD_COMPARE),
        windows::core::s!("main"),
        windows::core::s!("cs_5_1"),
    )?;
    // SAFETY: the embedded root signature and the bytecode are live
    // during creation. The pipeline descriptor borrows the root.
    unsafe {
        let root = device.CreateRootSignature(0, &shader)?;
        let pso = device.CreateComputePipelineState(&D3D12_COMPUTE_PIPELINE_STATE_DESC {
            pRootSignature: std::mem::transmute_copy(&root),
            CS: D3D12_SHADER_BYTECODE { pShaderBytecode: shader.as_ptr().cast(), BytecodeLength: shader.len() },
            ..Default::default()
        })?;
        #[cfg(feature = "diagnostics")]
        super::name(&pso, || crate::replay::play::COMPARE.into());
        Ok((root, pso))
    }
}

/// Hash disjoint runs into the same buffer used by the individual passes.
///
/// # Safety
/// The list and the matching root bindings are ready. All pieces are
/// in bounds, and runs share a source, size, and initial skew.
pub(super) unsafe fn record(list: &ID3D12GraphicsCommandList, runs: &[CardSpan], size: u32) -> u64 {
    let mut calls = 0;
    dispatches(runs, size, |words, groups| {
        // SAFETY: all constants read by the selected runs are provided.
        unsafe {
            list.SetComputeRoot32BitConstants(0, words.len() as u32, words.as_ptr().cast(), 0);
            list.Dispatch(groups, 1, 1);
        }
        calls += 1;
    });
    calls
}

const MAX_GROUPS: u32 = 65_535;
const RUNS: usize = 8;
const WORDS: usize = 4 + 4 * RUNS;

/// Root constants for a dispatch, followed by the number of DWORDs used.
struct Batch {
    words: [u32; WORDS],
    groups: u32,
    runs: usize,
}

impl Batch {
    fn new(size: u32, skew: u32) -> Self {
        let mut words = [0; WORDS];
        words[0] = skew;
        words[1] = size;
        Self { words, groups: 0, runs: 0 }
    }

    fn add(&mut self, first: u32, groups: u32) {
        self.groups += groups;
        let offset = 4 + 4 * self.runs;
        self.words[offset] = first;
        self.words[offset + 1] = self.groups;
        self.runs += 1;
        self.words[2] = self.runs as u32;
    }

    fn emit(&self, f: &mut impl FnMut(&[u32], u32)) {
        f(&self.words[..4 + 4 * self.runs], self.groups);
    }
}

/// Runs are disjoint and share a buffer, its size, and its initial skew.
pub(super) fn dispatches(runs: &[CardSpan], size: u32, mut emit: impl FnMut(&[u32], u32)) {
    let Some(first) = runs.first() else { return };
    let mut batch = Batch::new(size, first.skew);
    for run in runs {
        debug_assert_eq!(run.skew, first.skew);
        let mut offset = 0;
        while offset < run.pieces {
            if batch.runs == RUNS || batch.groups == MAX_GROUPS {
                batch.emit(&mut emit);
                batch = Batch::new(size, first.skew);
            }
            let groups = (run.pieces - offset).min(MAX_GROUPS - batch.groups);
            batch.add(run.first + offset, groups);
            offset += groups;
        }
    }
    if batch.runs > 0 {
        batch.emit(&mut emit);
    }
}

#[cfg(test)]
mod tests {
    use super::{dispatches, CardSpan, MAX_GROUPS};

    fn run(first: u32, pieces: u32) -> CardSpan {
        CardSpan { first, pieces, from: 0, to: 0, skew: 37 }
    }

    #[test]
    fn batches_keep_the_same_pieces_and_respect_dispatch_limits() {
        let runs = (0..17).map(|i| run(3 * i, 2)).collect::<Vec<_>>();
        let mut calls = Vec::new();
        let mut pieces = Vec::new();
        dispatches(&runs, 4 << 20, |words, groups| {
            assert_eq!(&words[..2], &[37, 4 << 20]);
            calls.push(groups);
            let mut begin = 0;
            for entry in words[4..].chunks_exact(4) {
                pieces.extend(entry[0]..entry[0] + entry[1] - begin);
                begin = entry[1];
            }
            assert_eq!(begin, groups);
        });
        assert_eq!(pieces, runs.iter().flat_map(|r| r.first..r.first + r.pieces).collect::<Vec<_>>());
        assert_eq!(calls, [16, 16, 2], "separate dirty spans can share a dispatch");

        let mut boundaries = Vec::new();
        dispatches(&[run(0, 0), run(4, MAX_GROUPS + 2), run(MAX_GROUPS + 9, 9)], u32::MAX, |words, groups| {
            boundaries.push((words[4], groups));
        });
        assert_eq!(boundaries, [(4, MAX_GROUPS), (MAX_GROUPS + 4, 11)]);
    }


    #[test]
    #[ignore = "D3D12 checksum verification and timings; run explicitly"]
    fn batched_rehash_preserves_bits_and_measures_dispatch_cost() {
        use super::super::{card_pass, host, transition};
        use super::*;

        let host = host().expect("D3D12 device required");
        let work = host.make_card_work().unwrap();
        let (root, pso) = make(&host.device).unwrap();
        const SIZE: u32 = 32 << 20;
        const PIECES: u32 = SIZE / 65536 + 1; // offset copy, including a tail piece
        const HASH_BYTES: u64 = PIECES as u64 * 16;
        let (upload, data) = host.upload_buffer(u64::from(SIZE)).unwrap();
        let (zero, zero_data) = host.upload_buffer(HASH_BYTES).unwrap();
        let capture = std::env::var_os("VICTORY_REHASH_TEST_INPUT").map(|file| {
            let contents = std::fs::read(file).unwrap();
            assert_eq!(contents.len(), SIZE as usize);
            contents
        });
        let source = host.uav_buffer(u64::from(SIZE)).unwrap();
        let outputs = [host.uav_buffer(HASH_BYTES).unwrap(), host.uav_buffer(HASH_BYTES).unwrap()];
        let back = host.read_back_buffer(16 + HASH_BYTES).unwrap();
        let mut stamps: Option<ID3D12QueryHeap> = None;
        // SAFETY: valid live resources for initialization and one queue.
        unsafe {
            host.device.CreateQueryHeap(&D3D12_QUERY_HEAP_DESC {
                Type: D3D12_QUERY_HEAP_TYPE_TIMESTAMP,
                Count: 2,
                ..Default::default()
            }, &mut stamps).unwrap();
            for i in 0..SIZE as usize / 65536 {
                std::ptr::write_bytes(data.add(i * 65536), (i as u8).wrapping_mul(33), 65536);
            }
            if let Some(contents) = &capture {
                std::ptr::copy_nonoverlapping(contents.as_ptr(), data, contents.len());
            }
            std::ptr::write_bytes(zero_data, 0, HASH_BYTES as usize);
            let fill = host.new_list().unwrap();
            fill.list.ResourceBarrier(&[transition(&source, D3D12_RESOURCE_STATE_COMMON, D3D12_RESOURCE_STATE_COPY_DEST)]);
            fill.list.CopyBufferRegion(&source, 0, &upload, 0, u64::from(SIZE));
            fill.list.ResourceBarrier(&[transition(&source, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE)]);
            fill.list.ResourceBarrier(&[transition(&work.differs.0, D3D12_RESOURCE_STATE_COMMON, D3D12_RESOURCE_STATE_UNORDERED_ACCESS)]);
            for output in &outputs {
                fill.list.ResourceBarrier(&[transition(output, D3D12_RESOURCE_STATE_COMMON, D3D12_RESOURCE_STATE_COPY_DEST)]);
                // Gaps
                // remain zero even after hashes around them are produced.
                fill.list.CopyBufferRegion(output, 0, &zero, 0, HASH_BYTES);
                fill.list.ResourceBarrier(&[transition(output, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_UNORDERED_ACCESS)]);
            }
            fill.list.Close().unwrap();
            host.execute_sync_internal(&fill);
        }
        let stamps = stamps.unwrap();
        let frequency = unsafe { host.queue.GetTimestampFrequency() }.unwrap();
        let run = |first, pieces| CardSpan { first, pieces, skew: 37, from: 0, to: 0 };
        let sparse = (0..PIECES).step_by(2).map(|first| run(first, 1)).collect::<Vec<_>>();
        let dense = [run(0, PIECES)];
        let measure = |runs: &[CardSpan], batched: bool| {
            let list = host.new_list().unwrap();
            let output = &outputs[usize::from(batched)];
            let calls;
            // SAFETY: live resources with matching root bindings; GPU
            // results are read only after execute_sync_internal completes.
            unsafe {
                let (root, pso) = if batched { (&root, &pso) } else { (&work.root, &work.pso) };
                list.list.SetComputeRootSignature(root);
                list.list.SetPipelineState(pso);
                list.list.SetComputeRootShaderResourceView(1, source.GetGPUVirtualAddress());
                list.list.SetComputeRootUnorderedAccessView(2, output.GetGPUVirtualAddress());
                if !batched {
                    list.list.SetComputeRootUnorderedAccessView(3, work.differs.0.GetGPUVirtualAddress());
                }
                list.list.EndQuery(&stamps, D3D12_QUERY_TYPE_TIMESTAMP, 0);
                if batched {
                    calls = record(&list.list, runs, SIZE);
                } else {
                    for span in runs { card_pass(&list.list, span, SIZE, 0, 0); }
                    calls = runs.len() as u64;
                }
                list.list.EndQuery(&stamps, D3D12_QUERY_TYPE_TIMESTAMP, 1);
                list.list.ResolveQueryData(&stamps, D3D12_QUERY_TYPE_TIMESTAMP, 0, 2, &back, 0);
                list.list.ResourceBarrier(&[transition(output, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_COPY_SOURCE)]);
                list.list.CopyBufferRegion(&back, 16, output, 0, HASH_BYTES);
                list.list.ResourceBarrier(&[transition(output, D3D12_RESOURCE_STATE_COPY_SOURCE, D3D12_RESOURCE_STATE_UNORDERED_ACCESS)]);
                list.list.Close().unwrap();
                host.execute_sync_internal(&list);
                let mut mapped = std::ptr::null_mut();
                back.Map(0, Some(&D3D12_RANGE { Begin: 0, End: (16 + HASH_BYTES) as usize }), Some(&mut mapped)).unwrap();
                let stamps = std::slice::from_raw_parts(mapped.cast::<u64>(), 2);
                let ms = stamps[1].saturating_sub(stamps[0]) as f64 * 1000.0 / frequency as f64;
                let bytes = std::slice::from_raw_parts(mapped.cast::<u8>().add(16), HASH_BYTES as usize).to_vec();
                back.Unmap(0, Some(&D3D12_RANGE { Begin: 0, End: 0 }));
                (calls, ms, bytes)
            }
        };

        for (label, runs, expected) in [("sparse", sparse.as_slice(), [257, 33]), ("dense", dense.as_slice(), [1, 1])] {
            let (legacy_calls, _, legacy) = measure(runs, false);
            let (batch_calls, _, batched) = measure(runs, true);
            assert_eq!([legacy_calls, batch_calls], expected);
            assert!(legacy == batched, "{label}: 128-bit checksums differ");
            assert!(legacy[..16].iter().any(|&byte| byte != 0));
            assert!(legacy[legacy.len() - 16..].iter().any(|&byte| byte != 0));
            if label == "sparse" {
                assert_eq!(&legacy[16..32], &[0; 16], "unselected pieces were overwritten");
            }
            let repeats = if crate::switch::on("VICTORY_D3D12_WARP") { 1 } else { 7 };
            let mut samples = [Vec::new(), Vec::new()];
            for i in 0..repeats {
                for batched in [i % 2 == 1, i % 2 == 0] {
                    samples[usize::from(batched)].push(measure(runs, batched).1);
                }
            }
            for values in &mut samples { values.sort_by(f64::total_cmp); }
            eprintln!(
                "rehash {label} ({}): {legacy_calls} -> {batch_calls} dispatches, {:.3} -> {:.3} ms, matching checksums",
                if crate::switch::on("VICTORY_D3D12_WARP") { "WARP" } else { "hardware" },
                samples[0][repeats / 2], samples[1][repeats / 2],
            );
        }
        unsafe { assert!(host.device.GetDeviceRemovedReason().is_ok()); }
    }
}
