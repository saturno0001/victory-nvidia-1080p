//! The title's buffer copies, done on the card at their place in the list
//! (`VICTORY_COPIES_IN_PLACE`, on by default; `0`: all at submission, on the
//! CPU, as before).
//!
//! A buffer copy was done in title memory when its list was submitted, before
//! any draw of the submission ran, and the host copies refreshed after it.
//! That is another order than the list's: draws ahead of the copy read what
//! it put; of two copies to the same bytes with a draw behind each, both
//! draws read the second; a source that a dispatch of the same submission
//! writes first was read as it was before it; and a destination the
//! submissions in the air still read changed under them (where its host copy
//! has one side only, `crate::shadow::card_all`).
//!
//! Now the list copies, in the destination's host copy: out of the source's
//! host copy where shaders write that one, else out of upload memory of the
//! list that takes the source's bytes when the list is submitted (a source
//! shaders never wrote is the title's CPU's, or a copy's put there earlier in
//! the submission). What is written there is a shader's write from then on:
//! the bytes are declared, and what the card made of them is put into title
//! memory before the title is told of the submission.
//!
//! Title memory takes the copy at submission as well, as it did: fills of
//! upload memory, textures and host copies that lie over the same bytes read
//! it there. The reference of the destination's host copy takes the same
//! bytes ([`Shadow::placed_copy`]), so what the landing finds is what the card
//! made of them afterwards (a counter copied to zero and counted up; a source
//! that a shader wrote in between), and nothing is sent up over it. Where
//! flights in the air may write the source or the destination this is left to
//! the landing: what they wrote is not in title memory yet, and what they
//! will put there must not stand over this copy's bytes. If a step of the
//! submission reads the destination on the CPU, it waits for them instead
//! ([`Placed::waits`]).
//!
//! Copies to memory that has no host copy yet are done as before: nothing on
//! the card has read or written it. So are those of more than 8 MiB out of
//! memory shaders do not write (streaming).

use super::*;
use crate::shadow::Shadow;

pub(super) fn on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_COPIES_IN_PLACE").is_none_or(|v| v != "0"))
}

/// The most bytes copied out of memory shaders do not write.
const MOST: usize = 8 << 20;

/// Since the last frame-rate line: copies at their place, their bytes, those
/// out of a host copy, and texture copies out of one.
pub(super) static STATS: [std::sync::atomic::AtomicU64; 4] = [const { std::sync::atomic::AtomicU64::new(0) }; 4];

#[cfg(feature = "diagnostics")]
pub(super) static CONSTANT_SNAPSHOTS: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

#[cfg(feature = "diagnostics")]
pub(super) static LARGE_CONSTANT_SNAPSHOTS: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

/// What the CPU does at submission for a copy at its place in a list.
pub(super) struct Placed {
    pub(super) dst: usize,
    pub(super) src: usize,
    pub(super) len: usize,
    /// The destination's host copy.
    pub(super) shadow: std::sync::Arc<Shadow>,
    /// Upload memory the list copies from, to be given the source's bytes.
    from: Option<usize>,
    /// Private GPU storage for a constant buffer read after this copy.
    constant: Option<(ID3D12Resource, u64)>,
}

impl Placed {
    /// Whether flights that write `written` are waited for.
    pub(super) fn waits(&self, written: &[(usize, usize)]) -> Waits {
        let source = touches(written, self.src, self.src + self.len);
        if source && self.from.is_some() {
            return Waits::Yes;
        }
        match source || touches(written, self.dst, self.dst + self.len) {
            true => Waits::ForReaders,
            false => Waits::No,
        }
    }

    /// At submission, in the order of the steps: the list's upload memory
    /// takes the source's bytes and, if `free` (no flight in the air may write
    /// source or destination), title memory at the destination does. Gives
    /// the bytes if it took them.
    pub(super) fn prepare(&self, free: bool) -> Option<Vec<u8>> {
        if !free && self.from.is_none() {
            return None;
        }
        let mut bytes = vec![0u8; self.len];
        // (What is not there reads as zeros, as any copy's source.)
        copy_mapped(bytes.as_mut_ptr(), self.src as *const u8, self.len, false);
        if let Some(to) = self.from {
            // SAFETY: the list's own upload memory of that many bytes.
            unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), to as *mut u8, self.len) };
        }
        if !free {
            return None;
        }
        copy_mapped(self.dst as *mut u8, bytes.as_ptr(), self.len, true);
        crate::watch::wrote(self.dst, self.len);
        // Title memory that is not all there was left alone.
        let mut there = vec![0u8; self.len];
        (read_into(self.dst as *const u8, &mut there) && there == bytes).then_some(bytes)
    }
}

/// A later CPU or GPU write can change what a descriptor should see.
fn placed_constant_source(steps: &[Step], last: usize, at: usize, len: usize) -> Option<&Placed> {
    let Step::Placed(copy) = steps.get(last)? else {
        return None;
    };
    if copy.dst != at || copy.len != len {
        return None;
    }
    let end = at.checked_add(len)?;
    let changed = steps[last + 1..].iter().any(|step| match *step {
        Step::Copy(dst, _, len_changed) | Step::GpuWrite(_, dst, len_changed) => {
            dst < end && at < dst.saturating_add(len_changed)
        }
        Step::Run(_) | Step::Placed(_) => true,
        _ => false,
    });
    (!changed).then_some(copy)
}

/// Whether a copy waits for flights before its submission is prepared: not;
/// yes, as it takes a source on the CPU that they may write; or only if
/// another step of the submission reads its destination on the CPU.
pub(super) enum Waits {
    No,
    ForReaders,
    Yes,
}

/// Whether a step of `runs` reads one of `ranges` on the CPU.
pub(super) fn read_by(runs: &[&HostList], mut ranges: Vec<(usize, usize)>) -> bool {
    join_ranges(&mut ranges, []);
    runs.iter().any(|list| {
        list.deferred().copies.iter().any(|step| match step {
            &Step::Copy(_, src, len) | &Step::Fill(_, src, len, _) => touches(&ranges, src, src + len),
            Step::Texture(staging) => {
                let (at, len) = staging.memory();
                touches(&ranges, at, at + len)
            }
            &Step::Plane((at, len), _) => touches(&ranges, at, at.saturating_add(len)),
            Step::Host(_, (from, to)) => touches(&ranges, *from, *to),
            Step::Placed(p) => p.from.is_some() && touches(&ranges, p.src, p.src + p.len),
            _ => false,
        })
    })
}

/// Everything recorded so far is done, and seen, before what follows.
///
/// # Safety
/// An open list.
unsafe fn wait_for_all(host: &Host, list: &ID3D12GraphicsCommandList) {
    // SAFETY: an open list.
    unsafe {
        wait(host, list, D3D12_GLOBAL_BARRIER {
            SyncBefore: D3D12_BARRIER_SYNC_ALL,
            SyncAfter: D3D12_BARRIER_SYNC_ALL,
            AccessBefore: D3D12_BARRIER_ACCESS_COMMON,
            AccessAfter: D3D12_BARRIER_ACCESS_COMMON,
        })
    };
}

/// Synchronize selected stages with a global barrier. Legacy adapters
/// keep the full wait regardless of the requested scopes.
///
/// # Safety
/// An open list and scopes covering the dependencies at this point.
unsafe fn wait(
    host: &Host,
    list: &ID3D12GraphicsCommandList,
    barrier: D3D12_GLOBAL_BARRIER,
) {
    // SAFETY: the caller's.
    unsafe {
        if enhanced(host) && let Ok(list) = list.cast::<ID3D12GraphicsCommandList7>() {
            list.Barrier(&[D3D12_BARRIER_GROUP {
                Type: D3D12_BARRIER_TYPE_GLOBAL,
                NumBarriers: 1,
                Anonymous: D3D12_BARRIER_GROUP_0 {
                    pGlobalBarriers: &barrier,
                },
            }]);
            return;
        }
    }
    // SAFETY: an open list.
    unsafe { wait_legacy(list) };
}

fn enhanced(host: &Host) -> bool {
    static ENHANCED: OnceLock<bool> = OnceLock::new();
    *ENHANCED.get_or_init(|| {
        let mut o = D3D12_FEATURE_DATA_D3D12_OPTIONS12::default();
        // SAFETY: a feature structure of its size.
        let known = unsafe {
            host.device.CheckFeatureSupport(
                D3D12_FEATURE_D3D12_OPTIONS12,
                (&raw mut o).cast(),
                size_of::<D3D12_FEATURE_DATA_D3D12_OPTIONS12>() as u32,
            )
        };
        known.is_ok() && o.EnhancedBarriersSupported.as_bool()
    })
}

/// # Safety
/// An open list.
unsafe fn wait_legacy(list: &ID3D12GraphicsCommandList) {
    // SAFETY: the caller's.
    unsafe {
        let alias = D3D12_RESOURCE_BARRIER {
            Type: D3D12_RESOURCE_BARRIER_TYPE_ALIASING,
            Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
            Anonymous: D3D12_RESOURCE_BARRIER_0 {
                Aliasing: std::mem::ManuallyDrop::new(D3D12_RESOURCE_ALIASING_BARRIER {
                    pResourceBefore: std::mem::ManuallyDrop::new(None),
                    pResourceAfter: std::mem::ManuallyDrop::new(None),
                }),
            },
        };
        let uav = D3D12_RESOURCE_BARRIER {
            Type: D3D12_RESOURCE_BARRIER_TYPE_UAV,
            Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
            Anonymous: D3D12_RESOURCE_BARRIER_0 {
                UAV: std::mem::ManuallyDrop::new(D3D12_RESOURCE_UAV_BARRIER {
                    pResource: std::mem::ManuallyDrop::new(None),
                }),
            },
        };
        list.ResourceBarrier(&[alias, uav]);
    }
}

/// Keep the copy after all previous accesses and make it visible to
/// all later accesses. The second wait can target the writes made by
/// the copy without changing the wait for its inputs.
///
/// # Safety
/// An open list and live buffer ranges on distinct resources.
unsafe fn copy_with_waits(
    host: &Host,
    list: &ID3D12GraphicsCommandList,
    (to, at): (&ID3D12Resource, u64),
    (from, offset): (&ID3D12Resource, u64),
    bytes: u64,
    scoped: bool,
) {
    // SAFETY: the caller's buffer ranges and command list.
    unsafe {
        wait_for_all(host, list);
        list.CopyBufferRegion(to, at, from, offset, bytes);
        if scoped {
            wait(host, list, D3D12_GLOBAL_BARRIER {
                SyncBefore: D3D12_BARRIER_SYNC_COPY,
                SyncAfter: D3D12_BARRIER_SYNC_ALL,
                AccessBefore: D3D12_BARRIER_ACCESS_COPY_DEST,
                AccessAfter: D3D12_BARRIER_ACCESS_COMMON,
            });
        } else {
            wait_for_all(host, list);
        }
    }
}

/// # Safety
/// The buffer is live, the list open, and the scopes cover both accesses.
unsafe fn buffer_wait(
    list: &ID3D12GraphicsCommandList7,
    buffer: &ID3D12Resource,
    before: (D3D12_BARRIER_SYNC, D3D12_BARRIER_ACCESS),
    after: (D3D12_BARRIER_SYNC, D3D12_BARRIER_ACCESS),
) {
    let mut barrier = D3D12_BUFFER_BARRIER {
        SyncBefore: before.0,
        SyncAfter: after.0,
        AccessBefore: before.1,
        AccessAfter: after.1,
        pResource: std::mem::ManuallyDrop::new(Some(buffer.clone())),
        Offset: 0,
        Size: u64::MAX,
    };
    // SAFETY: the live resource, list and barrier named by the caller.
    unsafe {
        list.Barrier(&[D3D12_BARRIER_GROUP {
            Type: D3D12_BARRIER_TYPE_BUFFER,
            NumBarriers: 1,
            Anonymous: D3D12_BARRIER_GROUP_0 { pBufferBarriers: &barrier },
        }]);
        std::mem::ManuallyDrop::drop(&mut barrier.pResource);
    }
}

/// The host copy of `[src, src + len)` if shaders write it: what it holds at
/// a place in a list is not what title memory holds at submission.
fn shaders_own(src: usize, len: usize) -> Option<std::sync::Arc<Shadow>> {
    crate::shadow::peek(src as u64, len as u64).filter(|s| s.written() && !s.in_place())
}

impl HostList {
    /// The material pass's complete indirect buffer, immediately after it writes.
    #[cfg(feature = "diagnostics")]
    pub(crate) fn capture_material_arguments(&self, shadow: &Shadow, address: u64, shader: &str) {
        const COUNT: usize = crate::capture::MATERIAL_DRAW_RECORDS;
        const BYTES: u64 = (COUNT * size_of::<D3D12_DRAW_ARGUMENTS>()) as u64;
        let Some(host) = host().filter(|h| enhanced(h)) else { return };
        let Ok(list) = self.list.cast::<ID3D12GraphicsCommandList7>() else { return };
        let Some(readback) = host.read_back_buffer(BYTES) else { return };
        let frame = crate::queue::presented() + 1;
        let source = &shadow.buffer;
        let common = (D3D12_BARRIER_SYNC_ALL, D3D12_BARRIER_ACCESS_COMMON);
        let read = (D3D12_BARRIER_SYNC_COPY, D3D12_BARRIER_ACCESS_COPY_SOURCE);
        // SAFETY: the caller identified the live UAV bound to this address
        // range. The list holds both resources until completion.
        unsafe {
            buffer_wait(&list, source, common, read);
            self.list.CopyBufferRegion(&readback, 0, source, shadow.offset(address), BYTES);
            buffer_wait(&list, source, read, common);
        }
        self.keep(source);
        self.deferred().indirect_draws.push(crate::capture::DrawArguments {
            frame, shader: shader.to_owned(), title_argument: address, readback, count: COUNT,
        });
    }

    /// Copies `len` bytes of title memory at `src` to `dst`, at this place of
    /// the list (see the file). `false` if it is to be done at submission.
    pub(crate) fn place_copy(&self, dst: usize, src: usize, len: usize) -> bool {
        if !on() {
            return false;
        }
        let Some(host) = host() else {
            return false;
        };
        let Some(to) = crate::shadow::peek(dst as u64, len as u64).filter(|s| !s.in_place()) else {
            return false;
        };
        let own = shaders_own(src, len);
        let scratch = match &own {
            Some(_) => None,
            None if len <= MOST => match self.scratch_at(len as u64) {
                Some(scratch) => Some(scratch),
                None => return false,
            },
            None => return false,
        };
        let at = to.offset(dst as u64);
        // What the title's CPU wrote around and under it so far goes first.
        to.refresh(self, dst as u64, len as u64);
        let scoped = crate::asked_for!("VICTORY_PLACED_COPY_SCOPED");
        // SAFETY: an open list; live buffers (the list holds the copies
        // and its scratch memory), with the ranges inside them.
        match (&own, &scratch) {
            (Some(from), _) => {
                from.refresh(self, src as u64, len as u64);
                let offset = from.offset(src as u64);
                if from.buffer.as_raw() == to.buffer.as_raw() {
                    let Some(between) = self.between(host, len as u64) else {
                        return false;
                    };
                    unsafe {
                        wait_for_all(host, &self.list);
                        self.list.CopyBufferRegion(&between, 0, &from.buffer, offset, len as u64);
                        self.list.ResourceBarrier(&[transition(&between, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_COPY_SOURCE)]);
                        wait_for_all(host, &self.list);
                        self.list.CopyBufferRegion(&to.buffer, at, &between, 0, len as u64);
                        wait_for_all(host, &self.list);
                    }
                } else {
                    unsafe {
                        copy_with_waits(host, &self.list, (&to.buffer, at), (&from.buffer, offset), len as u64, scoped)
                    };
                }
                STATS[2].fetch_add(1, Ordering::Relaxed);
            }
            (None, Some((from, offset, _))) => unsafe {
                copy_with_waits(host, &self.list, (&to.buffer, at), (from, *offset), len as u64, scoped);
            },
            (None, None) => return false,
        }
        STATS[0].fetch_add(1, Ordering::Relaxed);
        STATS[1].fetch_add(len as u64, Ordering::Relaxed);
        to.gpu_writes(self, dst as u64, len as u64);
        let mut deferred = self.deferred();
        deferred.last_placed = Some(deferred.copies.len());
        deferred.copies.push(Step::Placed(Placed {
            dst,
            src,
            len,
            shadow: to,
            from: scratch.map(|s| s.2 as usize),
            constant: None,
        }));
        deferred.title_written();
        self.changed_something();
        true
    }

    /// Capture a constant written by the most recent placed copy. The
    /// descriptor reads the GPU copy in this recording's command order.
    pub(crate) fn snapshot_placed_constant(&self, address: u64, bytes: u32) -> Option<(ID3D12Resource, u64)> {
        const ALIGNMENT: u32 = D3D12_CONSTANT_BUFFER_DATA_PLACEMENT_ALIGNMENT;
        if bytes == 0 || bytes > 4096 || !crate::asked_for!("VICTORY_PLACED_CONSTANT_SNAPSHOT") {
            return None;
        }
        if bytes > ALIGNMENT && !crate::asked_for!("VICTORY_PLACED_CONSTANT_SNAPSHOT_LARGE") {
            return None;
        }
        let at = usize::try_from(address).ok()?;
        let len = bytes as usize;
        let mut deferred = self.deferred();
        let last = deferred.last_placed?;
        let copy = placed_constant_source(&deferred.copies, last, at, len)?;
        if let Some(constant) = &copy.constant {
            return Some(constant.clone());
        }
        let host = host()?;
        if !enhanced(host) {
            return None;
        }
        let list = self.list.cast::<ID3D12GraphicsCommandList7>().ok()?;
        let buffer = host.uav_buffer(u64::from(bytes.next_multiple_of(ALIGNMENT)))?;
        let keep = buffer.cast::<windows::core::IUnknown>().ok()?;
        name(&buffer, || "constants after a placed copy".into());
        // SAFETY: the placed step owns the source shadow and its destination
        // range. The recording holds the private buffer in the same step.
        let gpu = unsafe {
            let source = &copy.shadow.buffer;
            let common = (D3D12_BARRIER_SYNC_ALL, D3D12_BARRIER_ACCESS_COMMON);
            let read = (D3D12_BARRIER_SYNC_COPY, D3D12_BARRIER_ACCESS_COPY_SOURCE);
            let write = (D3D12_BARRIER_SYNC_COPY, D3D12_BARRIER_ACCESS_COPY_DEST);
            let constant = (D3D12_BARRIER_SYNC_ALL_SHADING,
                D3D12_BARRIER_ACCESS_CONSTANT_BUFFER | D3D12_BARRIER_ACCESS_SHADER_RESOURCE);
            buffer_wait(&list, source, common, read);
            buffer_wait(&list, &buffer, common, write);
            self.list.CopyBufferRegion(&buffer, 0, source, copy.shadow.offset(address), u64::from(bytes));
            buffer_wait(&list, source, read, common);
            buffer_wait(&list, &buffer, write, constant);
            buffer.GetGPUVirtualAddress()
        };
        let Step::Placed(copy) = &mut deferred.copies[last] else { unreachable!() };
        copy.constant = Some((buffer.clone(), gpu));
        deferred.kept.push(keep);
        #[cfg(feature = "diagnostics")]
        if bytes > ALIGNMENT {
            LARGE_CONSTANT_SNAPSHOTS.fetch_add(1, Ordering::Relaxed);
        } else {
            CONSTANT_SNAPSHOTS.fetch_add(1, Ordering::Relaxed);
        }
        Some((buffer, gpu))
    }

    /// For a copy of `[src, src + len)` into a texture: a buffer (readable by
    /// copies) that holds what shaders wrote there, at this place of the list.
    /// `None` where shaders do not write it.
    pub(crate) fn place_source(&self, src: usize, len: usize) -> Option<ID3D12Resource> {
        if !on() {
            return None;
        }
        let host = host()?;
        let from = shaders_own(src, len)?;
        let between = self.between(host, len as u64)?;
        from.refresh(self, src as u64, len as u64);
        STATS[3].fetch_add(1, Ordering::Relaxed);
        // SAFETY: an open list; live buffers, ranges inside them.
        unsafe {
            wait_for_all(host, &self.list);
            self.list.CopyBufferRegion(&between, 0, &from.buffer, from.offset(src as u64), len as u64);
            self.list.ResourceBarrier(&[transition(&between, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_COPY_SOURCE)]);
            wait_for_all(host, &self.list);
        }
        Some(between)
    }

    /// A buffer on the card for this recording alone.
    fn between(&self, host: &Host, len: u64) -> Option<ID3D12Resource> {
        let buffer = host.uav_buffer(len.next_multiple_of(1 << 16))?;
        name(&buffer, || "bytes between copies".into());
        self.keep(&buffer);
        Some(buffer)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn placed_constant_snapshot_keeps_the_copy_before_a_later_write() {
        check_placed_constant_snapshot::<8>();
    }

    #[test]
    fn placed_constant_snapshot_handles_larger_constants() {
        if !crate::asked_for!("VICTORY_PLACED_CONSTANT_SNAPSHOT_LARGE") {
            return;
        }
        check_placed_constant_snapshot::<140>();
    }

    fn check_placed_constant_snapshot<const WORDS: usize>() {
        let Some(host) = host() else { return };
        if !enhanced(host) {
            return;
        }
        if !crate::asked_for!("VICTORY_PLACED_CONSTANT_SNAPSHOT") {
            return;
        }
        let bytes = (WORDS * size_of::<u32>()) as u64;
        let shader = compile(
            &r#"
cbuffer Data : register(b0) { uint4 words[REGISTER_COUNT]; }
ByteAddressBuffer raw : register(t0);
RWByteAddressBuffer output : register(u0);
[RootSignature("CBV(b0), SRV(t0), UAV(u0)")]
[numthreads(8, 1, 1)]
void main(uint3 id : SV_DispatchThreadID) {
    uint i = id.x;
    if (i >= REGISTER_COUNT * 4) return;
    uint a = words[i >> 2][i & 3];
    uint b = raw.Load(i * 4);
    output.Store(i * 4, a == b ? a : 0u);
}
"#.replace("REGISTER_COUNT", &(WORDS / 4).to_string()),
            windows::core::s!("main"),
            windows::core::s!("cs_5_1"),
        ).unwrap();
        // SAFETY: the bytecode lives through creation of the signature and PSO.
        let (root, pso): (ID3D12RootSignature, ID3D12PipelineState) = unsafe {
            let root = host.device.CreateRootSignature(0, &shader).unwrap();
            let pso = host.device.CreateComputePipelineState(&D3D12_COMPUTE_PIPELINE_STATE_DESC {
                pRootSignature: std::mem::transmute_copy(&root),
                CS: D3D12_SHADER_BYTECODE { pShaderBytecode: shader.as_ptr().cast(), BytecodeLength: shader.len() },
                ..Default::default()
            }).unwrap();
            (root, pso)
        };
        let (input, cpu) = host.upload_buffer(bytes * 2).unwrap();
        let expected: [u32; WORDS] = std::array::from_fn(|i| 73 + i as u32 * 19);
        let after = [0xdeadbeefu32; WORDS];
        // SAFETY: the mapped upload holds both inputs.
        unsafe {
            cpu.cast::<[u32; WORDS]>().write(expected);
            cpu.add(bytes as usize).cast::<[u32; WORDS]>().write(after);
        }
        let mut title = vec![0; (bytes + 32).next_multiple_of(256) as usize];
        let shadow = Shadow::send_test_copy(host.uav_buffer(title.len() as u64).unwrap(), &mut title);
        let commands = host.new_list().unwrap();
        let list = &commands.list;
        // SAFETY: the buffers are live and the list is open.
        unsafe { copy_with_waits(host, list, (&shadow.buffer, 32), (&input, 0), bytes, true) };
        {
            let mut deferred = commands.deferred();
            deferred.last_placed = Some(0);
            deferred.copies.push(Step::Placed(Placed {
                dst: 32, src: 0, len: bytes as usize, shadow: shadow.clone(),
                from: None, constant: None,
            }));
        }
        assert!(commands.snapshot_placed_constant(36, 28).is_none());
        let (constant, gpu) = commands.snapshot_placed_constant(32, bytes as u32).unwrap();
        assert_eq!(unsafe { constant.GetDesc() }.Width, bytes.next_multiple_of(256));
        assert_eq!(commands.snapshot_placed_constant(32, bytes as u32).unwrap().1, gpu);
        let output = host.uav_buffer(bytes).unwrap();
        let back = host.read_back_buffer(bytes).unwrap();
        {
            let mut deferred = commands.deferred();
            deferred.copies.push(Step::GpuWrite(shadow.clone(), 32, bytes as usize));
        }
        assert!(commands.snapshot_placed_constant(32, bytes as u32).is_none());
        // SAFETY: all ranges lie in live buffers held through the fence.
        unsafe {
            copy_with_waits(host, list, (&shadow.buffer, 32), (&input, bytes), bytes, true);
            list.SetComputeRootSignature(&root);
            list.SetPipelineState(&pso);
            list.SetComputeRootConstantBufferView(0, gpu);
            list.SetComputeRootShaderResourceView(1, constant.GetGPUVirtualAddress());
            list.SetComputeRootUnorderedAccessView(2, output.GetGPUVirtualAddress());
            list.Dispatch(WORDS.div_ceil(8) as u32, 1, 1);
            let enhanced = list.cast::<ID3D12GraphicsCommandList7>().unwrap();
            buffer_wait(&enhanced, &output,
                (D3D12_BARRIER_SYNC_COMPUTE_SHADING, D3D12_BARRIER_ACCESS_UNORDERED_ACCESS),
                (D3D12_BARRIER_SYNC_COPY, D3D12_BARRIER_ACCESS_COPY_SOURCE),
            );
            list.CopyBufferRegion(&back, 0, &output, 0, bytes);
        }
        commands.close();
        assert_eq!(host.log_messages(), None, "recording snapshot");
        host.execute_sync_internal(&commands);
        assert_eq!(host.log_messages(), None, "executing snapshot");
        // SAFETY: the fence completed and the readback contains WORDS words.
        unsafe {
            let mut data = std::ptr::null_mut();
            back.Map(0, Some(&D3D12_RANGE { Begin: 0, End: bytes as usize }), Some(&mut data)).unwrap();
            let actual = data.cast::<[u32; WORDS]>().read();
            back.Unmap(0, Some(&D3D12_RANGE::default()));
            assert_eq!(actual, expected);
        }
        eprintln!("placed constant snapshot returned all {WORDS} words through both CBV and SRV");
    }

    #[test]
    fn copy_scopes_preserve_shader_writes_and_reads() {
        let Some(host) = host() else { return };
        const WORDS: usize = 64;
        const BYTES: u64 = (WORDS * size_of::<u32>()) as u64;
        let shader = compile(
            r#"
ByteAddressBuffer input : register(t0);
RWByteAddressBuffer output : register(u0);
[RootSignature("SRV(t0), UAV(u0)")]
[numthreads(64, 1, 1)]
void main(uint3 id : SV_DispatchThreadID) {
    uint i = id.x;
    output.Store(i * 4, input.Load(i * 4) ^ 0x13579bdfu);
}
"#,
            windows::core::s!("main"),
            windows::core::s!("cs_5_1"),
        ).unwrap();
        // SAFETY: the bytecode and the root it embeds live through creation.
        let (root, pso): (ID3D12RootSignature, ID3D12PipelineState) = unsafe {
            let root = host.device.CreateRootSignature(0, &shader).unwrap();
            let pso = host.device.CreateComputePipelineState(&D3D12_COMPUTE_PIPELINE_STATE_DESC {
                pRootSignature: std::mem::transmute_copy(&root),
                CS: D3D12_SHADER_BYTECODE { pShaderBytecode: shader.as_ptr().cast(), BytecodeLength: shader.len() },
                ..Default::default()
            }).unwrap();
            (root, pso)
        };
        let expected: [u32; WORDS] = std::array::from_fn(|i| 0x12340000 + i as u32 * 17);
        let (input, cpu) = host.upload_buffer(BYTES).unwrap();
        // SAFETY: the new upload has space for all the words.
        unsafe { cpu.cast::<[u32; WORDS]>().write_volatile(expected) };
        for scoped in [false, true] {
            let src = host.uav_buffer(BYTES).unwrap();
            let dst = host.uav_buffer(BYTES).unwrap();
            let back = host.read_back_buffer(BYTES).unwrap();
            let commands = host.new_list().unwrap();
            let list = &commands.list;
            // SAFETY: live resources of BYTES bytes and an open list.
            unsafe {
                list.SetComputeRootSignature(&root);
                list.SetPipelineState(&pso);
                list.SetComputeRootShaderResourceView(0, input.GetGPUVirtualAddress());
                list.SetComputeRootUnorderedAccessView(1, src.GetGPUVirtualAddress());
                list.Dispatch(1, 1, 1);
                copy_with_waits(host, list, (&dst, 0), (&src, 0), BYTES, scoped);
                list.SetComputeRootShaderResourceView(0, dst.GetGPUVirtualAddress());
                list.SetComputeRootUnorderedAccessView(1, src.GetGPUVirtualAddress());
                list.Dispatch(1, 1, 1);
                wait_for_all(host, list);
                list.CopyBufferRegion(&back, 0, &src, 0, BYTES);
            }
            assert_eq!(host.log_messages(), None, "recording with copy scopes {scoped}");
            commands.close();
            assert_eq!(host.log_messages(), None, "closing with copy scopes {scoped}");
            host.execute_sync_internal(&commands);
            // SAFETY: the queue completed and wrote the whole readback.
            unsafe {
                let mut data = std::ptr::null_mut();
                back.Map(0, Some(&D3D12_RANGE { Begin: 0, End: BYTES as usize }), Some(&mut data)).unwrap();
                let actual = data.cast::<[u32; WORDS]>().read();
                back.Unmap(0, Some(&D3D12_RANGE { Begin: 0, End: 0 }));
                for (i, (actual, expected)) in actual.into_iter().zip(expected).enumerate() {
                    assert_eq!(actual, expected, "copy scopes {scoped}, dword {i}");
                }
            }
        }
    }

    /// What copies with two sides cost to make (ignored: a measurement for
    /// `VICTORY_CARD_ALL`): buffers of 64 KiB on the card and in the PC's
    /// memory.
    #[test]
    #[ignore]
    fn small_buffers_cost() {
        let Some(host) = super::host() else {
            return;
        };
        const N: usize = 1000;
        let used = || host.video_memory().map_or(0, |m| m[1] >> 20);
        let before = used();
        let t = std::time::Instant::now();
        let card: Vec<_> = (0..N).map(|_| host.uav_buffer(1 << 16)).collect();
        let card_us = t.elapsed().as_micros() as f64 / N as f64;
        let after = used();
        let t = std::time::Instant::now();
        let pc: Vec<_> = (0..N).map(|_| host.shared_buffer(1 << 16)).collect();
        let pc_us = t.elapsed().as_micros() as f64 / N as f64;
        println!(
            "{N} buffers of 64 KiB: on the card {card_us:.0} us each, {} MB of its memory; in the PC's memory {pc_us:.0} us each",
            after.saturating_sub(before)
        );
        drop((card, pc));
    }
}
