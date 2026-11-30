//! Bounded return of changed card pages in the flight's own compare list.
use super::*;

const PAGE: usize = 65536;
const LIMIT: usize = 32;
const HEADER: usize = 4096;
const TABLE_AT: usize = 512;
const MAX_SOURCES: usize = 8;
const MAX_PAGES: u32 = 256;
const MAX_LIVE: usize = 8;

const SHADER: &str = r#"

#define RS "RootConstants(num32BitConstants=3, b0), UAV(u0), UAV(u1), SRV(t0), SRV(t1), SRV(t2), SRV(t3), SRV(t4), SRV(t5), SRV(t6), SRV(t7)"
cbuffer Plan : register(b0) { uint page_count; uint range_count; uint first_flag; }
RWByteAddressBuffer flags : register(u0);
RWByteAddressBuffer staged : register(u1);
ByteAddressBuffer s0 : register(t0);
ByteAddressBuffer s1 : register(t1);
ByteAddressBuffer s2 : register(t2);
ByteAddressBuffer s3 : register(t3);
ByteAddressBuffer s4 : register(t4);
ByteAddressBuffer s5 : register(t5);
ByteAddressBuffer s6 : register(t6);
ByteAddressBuffer s7 : register(t7);

groupshared uint count;
[RootSignature(RS)]
[numthreads(64,1,1)]
void scan(uint thread : SV_GroupIndex) {
    if (thread == 0) count = 0;
    GroupMemoryBarrierWithGroupSync();
    [loop]
    for (uint flag = thread; flag < page_count; flag += 64) {
        if ((flags.Load((first_flag + flag)*4) & 1u) != 0) {
            uint slot;
            InterlockedAdd(count,1,slot);
            if (slot < 32) staged.Store(4 + slot*4, flag);
        }
    }
    GroupMemoryBarrierWithGroupSync();
    if (thread == 0) staged.Store(0, count);
}
uint4 read_source(uint source, uint at) {
    [branch] switch (source) {
        case 0: return s0.Load4(at);
        case 1: return s1.Load4(at);
        case 2: return s2.Load4(at);
        case 3: return s3.Load4(at);
        case 4: return s4.Load4(at);
        case 5: return s5.Load4(at);
        case 6: return s6.Load4(at);
        case 7: return s7.Load4(at);
    }
    return 0;
}
[RootSignature(RS)]
[numthreads(64,1,1)]
void gather(uint3 group : SV_GroupID, uint thread : SV_GroupIndex) {
    const uint n = staged.Load(0);
    if (n > 32 || group.x >= n) return;
    const uint flag = staged.Load(4 + group.x * 4);
    uint range = 0;
    [loop]
    for (; range < range_count; ++range) {
        if (flag < staged.Load(512 + range*24 + 8)) break;
    }
    if (range == range_count) return;
    const uint base = 512 + range * 24;
    const uint4 range_head = staged.Load4(base);
    const uint2 range_tail = staged.Load2(base + 16);
    const uint piece = range_head.y + flag - range_head.x;
    const uint skew = range_head.w;
    const uint from = (max(piece*65536u, skew)-skew)&~15u;
    const uint to = (min((piece+1)*65536u-skew,range_tail.x)+15u)&~15u;
    [loop]
    for (uint at = from + thread * 16; at < to; at += 1024) {
        staged.Store4(4096 + group.x * 65536 + at - from, read_source(range_tail.y, at));
    }
}
"#;

fn on() -> bool {
    crate::asked_for!("VICTORY_STAGED_RETURN")
}

pub(super) fn landed() {
    static FIRST: std::sync::Once = std::sync::Once::new();
    FIRST.call_once(|| tracing::info!("returned changed card pages with the flight's compare"));
}

struct Passes {
    root: ID3D12RootSignature,
    scan: ID3D12PipelineState,
    gather: ID3D12PipelineState,
}

fn passes(host: &Host) -> Option<&'static Passes> {
    use windows::core::s;
    static PASSES: OnceLock<Option<Passes>> = OnceLock::new();
    PASSES.get_or_init(|| {
        let scan = compile(SHADER, s!("scan"), s!("cs_5_1")).ok()?;
        let gather = compile(SHADER, s!("gather"), s!("cs_5_1")).ok()?;
        // SAFETY: both shaders have the same embedded signature. The blobs
        // and signature live through pipeline creation.
        unsafe {
            let root: ID3D12RootSignature = host.device.CreateRootSignature(0, &scan).ok()?;
            let pipeline = |code: &[u8]| host.device.CreateComputePipelineState::<ID3D12PipelineState>(
                &D3D12_COMPUTE_PIPELINE_STATE_DESC {
                    pRootSignature: std::mem::transmute_copy(&root),
                    CS: D3D12_SHADER_BYTECODE { pShaderBytecode: code.as_ptr().cast(), BytecodeLength: code.len() },
                    ..Default::default()
                },
            ).ok();
            let scan = pipeline(&scan)?;
            let gather = pipeline(&gather)?;
            Some(Passes { root, scan, gather })
        }
    }).as_ref()
}

pub(super) fn prepare(host: &Host) -> windows::core::Result<()> {
    if on() {
        passes(host).ok_or_else(windows::core::Error::empty)?;
    }
    Ok(())
}

struct Memory {
    buffer: ID3D12Resource,
    mapped: usize,
}

static POOL: Mutex<(usize, Vec<Memory>)> = Mutex::new((0, Vec::new()));

fn take(host: &Host) -> Option<Memory> {
    let mut pool = POOL.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(memory) = pool.1.pop() {
        return Some(memory);
    }
    if pool.0 >= MAX_LIVE {
        return None;
    }
    let (buffer, mapped) = host.shared_buffer((HEADER + LIMIT * PAGE) as u64)?;
    pool.0 += 1;
    Some(Memory { buffer, mapped: mapped as usize })
}

pub(super) struct Staged {
    memory: Option<Memory>,
    pass: &'static Passes,
    sources: Vec<u64>,
    words: [u32; 3],
}

impl Drop for Staged {
    fn drop(&mut self) {
        if let Some(memory) = self.memory.take() {
            POOL.lock().unwrap_or_else(|e| e.into_inner()).1.push(memory);
        }
    }
}

impl Staged {
    pub(super) fn new(host: &Host, ranges: &[CardRange]) -> Option<Self> {
        if !on() || !relay_copy() || ranges.is_empty() || ranges.len() > (HEADER - TABLE_AT) / 24 {
            return None;
        }
        let first = ranges[0].at;
        let mut pages = 0u32;
        let mut table = Vec::with_capacity(ranges.len());
        let mut sources = Vec::new();
        for range in ranges {
            if !range.compared || range.picked || range.at != first.checked_add(pages)? {
                return None;
            }
            let start = pages;
            pages = pages.checked_add(range.span.pieces)?;
            if pages > MAX_PAGES || range.span.pieces == 0 {
                return None;
            }
            let size = u32::try_from(range.shadow.card_hash_size()).ok()?;
            let end = range.span.first.checked_add(range.span.pieces)?;
            // Both the shader's page multiplication and its tail's
            // rounding have to fit in 32 bits.
            end.checked_mul(PAGE as u32)?;
            size.checked_add(15)?;
            // SAFETY: the plan keeps each source buffer alive.
            let address = unsafe { range.shadow.buffer.GetGPUVirtualAddress() };
            let source = if let Some(i) = sources.iter().position(|&a| a == address) {
                i
            } else {
                if sources.len() == MAX_SOURCES {
                    return None;
                }
                let index = sources.len();
                sources.push(address);
                index
            };
            table.push([start, range.span.first, pages, range.span.skew, size, source as u32]);
        }
        let pass = passes(host)?;
        let memory = take(host)?;
        // SAFETY: the mapping is ours until this plan is dropped after its
        // fence. The table is bounded by the space in the header.
        unsafe {
            std::ptr::copy_nonoverlapping(
                table.as_ptr(), (memory.mapped + TABLE_AT) as *mut [u32; 6], table.len(),
            );
        }
        Some(Self { memory: Some(memory), pass, sources, words: [pages, table.len() as u32, first] })
    }

    /// # Safety
    /// The list is open and follows the compare for these flags. The plan
    /// keeps the mapped result and all source buffers through the fence.
    pub(super) unsafe fn record(&self, list: &ID3D12GraphicsCommandList, flags: &ID3D12Resource) {
        let buffer = &self.memory.as_ref().unwrap().buffer;
        let barrier = |resource: &ID3D12Resource| D3D12_RESOURCE_BARRIER {
            Type: D3D12_RESOURCE_BARRIER_TYPE_UAV,
            Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
            Anonymous: D3D12_RESOURCE_BARRIER_0 {
                UAV: std::mem::ManuallyDrop::new(D3D12_RESOURCE_UAV_BARRIER {
                    pResource: std::mem::ManuallyDrop::new(Some(resource.clone())),
                }),
            },
        };
        // SAFETY: the caller's list and live buffers. Barrier descriptors
        // borrow the COM interfaces, so release the temporary clones.
        unsafe {
            let sync = |resource: &ID3D12Resource| {
                let mut barrier = barrier(resource);
                list.ResourceBarrier(std::slice::from_ref(&barrier));
                std::mem::ManuallyDrop::drop(&mut (*barrier.Anonymous.UAV).pResource);
            };
            sync(flags);
            list.SetComputeRootSignature(&self.pass.root);
            list.SetPipelineState(&self.pass.scan);
            list.SetComputeRoot32BitConstants(0, 3, self.words.as_ptr().cast(), 0);
            list.SetComputeRootUnorderedAccessView(1, flags.GetGPUVirtualAddress());
            list.SetComputeRootUnorderedAccessView(2, buffer.GetGPUVirtualAddress());
            for i in 0..MAX_SOURCES {
                let address = self.sources.get(i).copied().unwrap_or(self.sources[0]);
                list.SetComputeRootShaderResourceView(3 + i as u32, address);
            }
            list.Dispatch(1, 1, 1);
            sync(buffer);
            list.SetPipelineState(&self.pass.gather);
            list.Dispatch(LIMIT as u32, 1, 1);
        }
    }

    /// # Safety
    /// The owning flight's fence has completed. Maps each piece only when
    /// the staged pages cover all of this landing's reads.
    pub(super) unsafe fn place(
        &self, ranges: &[CardRange], pieces: &mut [torn::Landed],
    ) -> Option<(usize, u64)> {
        let data = self.memory.as_ref()?.mapped;
        // SAFETY: the caller waited for the fence. This allocation has
        // space for the counter and LIMIT offsets written by the shader.
        let header = unsafe { std::slice::from_raw_parts(data as *const u32, LIMIT + 1) };
        let n = usize::try_from(header[0]).ok()?;
        if n > LIMIT || n == 0 {
            return None;
        }
        let mut pages = Vec::with_capacity(n);
        let mut bytes = 0u64;
        for (slot, &flag) in header[1..=n].iter().enumerate() {
            let flag = flag.checked_add(self.words[2])?;
            let r = ranges.iter().find(|r| flag >= r.at && flag - r.at < r.span.pieces)?;
            let piece = r.span.first + flag - r.at;
            let (lo, hi) = r.shadow.card_hashed(piece);
            bytes += (hi - lo) as u64;
            pages.push((r.shadow.id(), piece, lo, hi, (HEADER + slot * PAGE) as u64));
        }
        let locations: Option<Vec<_>> = pieces.iter().map(|(shadow, lo, hi, _)| {
            let piece = shadow.card_piece_of(*lo);
            let &(_, _, from, _, out) = pages.iter().find(|&&(id, p, a, b, _)| {
                id == shadow.id() && p == piece && a <= *lo && *hi <= b
            })?;
            Some(out + (*lo - from) as u64)
        }).collect();
        for (piece, offset) in pieces.iter_mut().zip(locations?) {
            piece.3 = offset;
        }
        Some((data, bytes))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "uses D3D12 and reads the VICTORY_STAGED_RETURN and VICTORY_RELAY_COPY switches"]
    fn staged_return_is_immutable_after_a_later_write() {
        const SIZE: usize = PAGE + 16;
        let host = host().expect("D3D12 device");
        let from = |byte: u8| {
            let (buffer, data) = host.upload_buffer(SIZE as u64).expect("upload memory");
            // SAFETY: the allocated mapped range is ours.
            unsafe { std::ptr::write_bytes(data, byte, SIZE) };
            buffer
        };
        let mut cpu_a = vec![0u8; SIZE];
        let mut cpu_b = vec![0u8; SIZE];
        let a = crate::shadow::Shadow::send_test_copy(host.uav_buffer(SIZE as u64).unwrap(), &mut cpu_a);
        let b = crate::shadow::Shadow::send_test_copy(host.uav_buffer(SIZE as u64).unwrap(), &mut cpu_b);
        let first = from(43);
        let other = from(71);
        let later = from(106);
        let (flags, bits) = host.shared_buffer(512).expect("comparison flags");
        let ranges = |at: u32| [
            CardRange {
                shadow: a.clone(),
                declared: (0, SIZE),
                span: a.card_span(0, SIZE).unwrap(),
                at,
                compared: true,
                picked: false,
            },
            CardRange {
                shadow: b.clone(),
                declared: (0, SIZE),
                span: b.card_span(0, SIZE).unwrap(),
                at: at + 2,
                compared: true,
                picked: false,
            },
        ];
        let first_ranges = ranges(12);
        let later_ranges = ranges(32);
        let earlier = Staged::new(host, &first_ranges).expect("initial staged result");
        let last = Staged::new(host, &later_ranges).expect("second staged result");
        assert_ne!(earlier.memory.as_ref().unwrap().mapped, last.memory.as_ref().unwrap().mapped);
        let list = host.new_list().expect("recording list");
        let commands = &list.list;
        let copy_to = D3D12_RESOURCE_STATE_COPY_DEST;
        let read = D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE;
        // SAFETY: mapped flag words belong to this test. Copy sources and
        // destinations are live through the list's two staging passes.
        unsafe {
            std::ptr::write_bytes(bits, 0, 512);
            let word = bits.cast::<u32>();
            word.add(12).write(1);
            word.add(15).write(1);
            word.add(32).write(1);
            word.add(35).write(1);
            commands.ResourceBarrier(&[transition(
                &flags, D3D12_RESOURCE_STATE_COMMON, D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
            )]);
            commands.CopyBufferRegion(&a.buffer, 0, &first, 0, SIZE as u64);
            commands.CopyBufferRegion(&b.buffer, 0, &other, 0, SIZE as u64);
            commands.ResourceBarrier(&[
                transition(&a.buffer, copy_to, read),
                transition(&b.buffer, copy_to, read),
            ]);
            earlier.record(commands, &flags);
            commands.ResourceBarrier(&[transition(&a.buffer, read, copy_to)]);
            commands.CopyBufferRegion(&a.buffer, 0, &later, 0, SIZE as u64);
            commands.ResourceBarrier(&[transition(&a.buffer, copy_to, read)]);
            last.record(commands, &flags);
        }
        list.close();
        host.execute(&[&list]);
        // SAFETY: the list, including both snapshots, has finished. Both
        // input buffers and staging allocations remain live.
        unsafe {
            host.device.GetDeviceRemovedReason().unwrap();
            for (stage, ranges, want) in [(&earlier, &first_ranges, 43), (&last, &later_ranges, 106)] {
                let mut pieces = [(a.clone(), 2, 19, 0), (b.clone(), PAGE + 2, SIZE, 0)];
                let (data, bytes) = stage.place(ranges, &mut pieces).expect("staged coverage");
                assert_eq!(bytes, SIZE as u64);
                for ((_, lo, hi, at), want) in pieces.into_iter().zip([want, 71]) {
                    let bytes = std::slice::from_raw_parts((data + at as usize) as *const u8, hi - lo);
                    assert!(bytes.iter().all(|&b| b == want));
                }
                let mut missing = [(a.clone(), 2, 19, 42), (a.clone(), PAGE + 2, SIZE, 75)];
                assert!(stage.place(ranges, &mut missing).is_none());
                assert_eq!([missing[0].3, missing[1].3], [42, 75]);
            }
        }
    }
}
