//! Clamps of many executions in one pass: the arguments of every indirect
//! execution between two points where they may change are bounded together,
//! at the first of them.
//!
//! The executions that come after it are not known yet when the pass is
//! recorded, so it reads what to clamp from a table of jobs in upload
//! memory, which the CPU goes on filling while the list is recorded: the
//! pass is as wide as the table and its threads past the count do nothing.
//! An execution that asks for a record already in the table (the title's
//! tile classes) reads the same clamped one.
//!
//! What the records charge the list's budget is as for records clamped
//! alone, times the executions that read them.
//! `VICTORY_INDIRECT_BATCH_LIGHT=1` skips mesh and budget log counters.
//! `VICTORY_INDIRECT_BATCH_SINGLE=1` handles a one-job table without group synchronization.
//! `VICTORY_INDIRECT_BATCH_SIZED=1` dispatches only enough groups for the completed table.

use windows::Win32::Graphics::Direct3D12::*;

use super::{Clamp, uav_barrier};
use crate::host::transition;

/// The jobs of one pass.
pub(crate) const JOBS: u32 = 256;
/// Keep in sync with the HLSL thread group size.
const THREADS: u32 = 64;
const DISPATCH_OFFSET: u64 = size_of::<u32>() as u64;
/// The bytes of its table in upload memory: the count, then the jobs.
/// Packed mesh constants grow from the end toward the last job.
pub(crate) const TABLE: u64 = 16 + 16 * JOBS as u64;
/// The bytes of a clamped record's place in the scratch buffer.
pub(crate) const SLOT: u32 = 32;
/// The source buffers a pass can read.
pub(crate) const SOURCES: usize = 4;
/// The most executions charged by one job: the most a record costs (2^26)
/// as often still fits 32 bits.
pub(crate) const TIMES: u32 = 31;
const MESH: u32 = 10;
const MESH_CONSTANT_BYTES: u32 = 5 * 4;

pub(crate) const SOURCE: &str = r#"
#define RS "SRV(t0), SRV(t1), SRV(t2), SRV(t3), SRV(t4), UAV(u0), UAV(u1)"
ByteAddressBuffer src0 : register(t0);
ByteAddressBuffer src1 : register(t1);
ByteAddressBuffer src2 : register(t2);
ByteAddressBuffer src3 : register(t3);
// The count, 12 bytes for optional dispatch arguments, then per job: source (bits 0-1), kind
// (4-7), words (8-11) and the executions that read it (16-31); the
// record's offset in the source; its place in the scratch buffer; the
// offset of five mesh constants in jobs, or zero for unmodified signatures.
ByteAddressBuffer jobs : register(t4);
RWByteAddressBuffer dst_args : register(u0);
RWByteAddressBuffer budget : register(u1);
static const uint BUDGET = 1u << 27;
static const uint GROUPS = 1u << 20;
groupshared uint costs[64];
groupshared uint fits[64];
groupshared uint largest_asked;
groupshared uint all_asked;
uint load(uint source, uint at) {
    if (source == 0) return src0.Load(at);
    if (source == 1) return src1.Load(at);
    if (source == 2) return src2.Load(at);
    return src3.Load(at);
}
void store_record(uint4 job, uint kind, uint words, uint record[5], bool fit) {
    if (!fit) {
        record[0] = 0;
        record[1] = 0;
        if (kind > 1) {
            record[2] = 0;
        }
    }
    uint dst = job.z;
    if (job.w != 0) {
        dst_args.Store4(dst, jobs.Load4(job.w));
        dst_args.Store(dst + 16, jobs.Load(job.w + 16));
        dst += 20;
    }
    for (uint s = 0; s < words; s++) {
        dst_args.Store(dst + s * 4, record[s]);
    }
}
#if BATCH_SINGLE
bool reserve_one(uint cost) {
    if (cost == 0) return true;
    uint before;
    budget.InterlockedOr(0, 0, before);
    [allow_uav_condition]
    while (before < BUDGET) {
        bool fit = cost <= BUDGET - before;
        if (!fit && !REST) return false;
        uint after = fit ? before + cost : BUDGET;
        uint seen;
        budget.InterlockedCompareExchange(0, before, after, seen);
        if (seen == before) return fit;
        before = seen;
    }
    return false;
}
#endif
[RootSignature(RS)]
[numthreads(64, 1, 1)]
void main(uint3 id : SV_DispatchThreadID, uint gi : SV_GroupIndex, uint3 group : SV_GroupID) {
    uint count = jobs.Load(0);
#if BATCH_FAST
    uint first = group.x * 64;
    // The table is filled before submission. Every lane in an empty
    // group can return before the group-shared work and barriers.
    if (first >= count) return;
#else
    uint first = id.x - gi;
#endif
    bool active = id.x < count;
    uint4 job = uint4(0, 0, 0, 0);
    uint record[5] = {0, 0, 0, 0, 0};
    uint cost = 0;
    uint asked = 0;
    uint kind = 0;
    uint words = 0;
    // As the clamp of one execution (`super::SOURCE`) bounds them.
    if (active) {
        job = jobs.Load4(16 + id.x * 16);
        kind = (job.x >> 4) & 15;
        words = min((job.x >> 8) & 15, 5);
        for (uint w = 0; w < words; w++) {
            record[w] = load(job.x & 3, job.y + w * 4);
        }
        if (kind <= 1) {
            if (record[0] >= 1u << 23) {
                record[0] = 0;
                record[1] = 0;
            }
            record[1] = min(record[1], (1u << 26) / max(record[0], 1u));
            cost = record[0] * record[1];
        } else if (kind == 2) {
            uint3 g = uint3(record[0], record[1], record[2]);
            g = min(g, uint3(g.x <= WIDEST ? WIDEST : 65535u, 65535u, 65535u));
            if ((g.y != 0 && g.x > GROUPS / g.y) || (g.z != 0 && g.x * g.y > GROUPS / g.z)) {
                g = uint3(0, 0, 0);
            }
            cost = g.x * g.y * g.z * 64u;
            record[0] = g.x;
            record[1] = g.y;
            record[2] = g.z;
        } else {
            if (record[0] > 65535u) {
                record[0] = 0;
                record[1] = 0;
                record[2] = 0;
            }
            asked = record[0];
            record[1] = min(record[1], 1u);
            record[2] = min(record[2], 1u);
            cost = record[0] * record[1] * record[2] * 128u;
        }
        cost *= job.x >> 16;
    }
#if BATCH_SINGLE
    // A one-job table has only one writer and no shared data to synchronize.
    [branch] if (count == 1) {
        if (active) {
            bool fit = reserve_one(cost);
#if !BATCH_LIGHT
            uint told;
            if (!fit) budget.InterlockedAdd(12, 1, told);
            if (cost >= (1u << 22)) budget.InterlockedMax(16, cost, told);
            if (asked > 0) {
                budget.InterlockedMax(4, asked, told);
                budget.InterlockedAdd(8, min(asked, 1u << 24), told);
            }
#endif
            store_record(job, kind, words, record, fit);
        }
        return;
    }
#endif
#if !BATCH_LIGHT
    if (gi == 0) {
        largest_asked = 0;
        all_asked = 0;
    }
#endif
    costs[gi] = cost;
    GroupMemoryBarrierWithGroupSync();
#if !BATCH_LIGHT
    if (active && kind > 2) {
        uint was;
        InterlockedMax(largest_asked, asked, was);
        InterlockedAdd(all_asked, min(asked, 1u << 24), was);
    }
#endif
    uint n = count > first ? min(64u, count - first) : 0u;
    if (gi == 0 && n > 0) {
        uint before;
        budget.InterlockedOr(0, 0, before);
        uint refused = 0;
        uint biggest = 0;
#if BATCH_FAST
        // Prepare the decisions together with the reservation. A failed
        // reservation recomputes them before other lanes read the fits.
        [allow_uav_condition]
        while (true) {
            uint next = before;
            refused = 0;
            biggest = 0;
            for (uint j = 0; j < n; j++) {
                uint c = costs[j];
                uint fit = 1;
                if (c > 0) {
                    fit = (next < BUDGET && BUDGET - next >= c) ? 1u : 0u;
                    next = (fit != 0) ? (next + c) : (REST ? BUDGET : next);
                    refused += 1 - fit;
                    biggest = max(biggest, c);
                }
                fits[j] = fit;
            }
            if (before >= BUDGET || next == before) break;
            uint prev;
            budget.InterlockedCompareExchange(0, before, next, prev);
            if (prev == before) break;
            before = prev;
        }
#else
        [allow_uav_condition]
        while (before < BUDGET) {
            uint next = before;
            for (uint j = 0; j < n; j++) {
                uint c = costs[j];
                if (c > 0 && next < BUDGET) {
                    next = (BUDGET - next < c) ? (REST ? BUDGET : next) : (next + c);
                }
            }
            if (next == before) break;
            uint prev;
            budget.InterlockedCompareExchange(0, before, next, prev);
            if (prev == before) break;
            before = prev;
        }
        uint at = before;
        for (uint k = 0; k < n; k++) {
            uint c = costs[k];
            uint fit = 1;
            if (c > 0) {
                fit = (at < BUDGET && BUDGET - at >= c) ? 1u : 0u;
                at = (at >= BUDGET || BUDGET - at < c) ? (REST ? BUDGET : at) : (at + c);
                refused += 1 - fit;
                biggest = max(biggest, c);
            }
            fits[k] = fit;
        }
#endif
#if !BATCH_LIGHT
        // Diagnostics: the records that run empty for want of budget, and
        // the largest cost there was (small ones are not told).
        uint told;
        if (refused > 0) {
            budget.InterlockedAdd(12, refused, told);
        }
        if (biggest >= (1u << 22)) {
            budget.InterlockedMax(16, biggest, told);
        }
#endif
    }
    GroupMemoryBarrierWithGroupSync();
#if !BATCH_LIGHT
    if (gi == 0 && n > 0 && all_asked > 0) {
        uint was;
        budget.InterlockedMax(4, largest_asked, was);
        budget.InterlockedAdd(8, all_asked, was);
    }
#endif
    if (!active) {
        return;
    }
    store_record(job, kind, words, record, fits[gi] != 0);
}
"#;

/// The words of a record of `kind` (PC argument numbering).
pub(crate) fn words(kind: u32) -> Option<u32> {
    super::min_stride(kind).map(|bytes| bytes / 4)
}

/// A job's first word.
pub(crate) fn job(source: u32, kind: u32, times: u32) -> u32 {
    source | (kind << 4) | (words(kind).unwrap_or(0) << 8) | (times << 16)
}

/// The jobs of a pass as the CPU fills them ([`SOURCE`]), and where it
/// keeps which record is where.
#[derive(Default)]
pub(crate) struct Table {
    /// The table in upload memory ([`TABLE`] bytes).
    at: usize,
    /// The place of the first clamped record in the scratch buffer.
    base: u32,
    /// The host copies it can read, by number ([`crate::shadow::Shadow::id`];
    /// 0: none).
    sources: [u64; SOURCES],
    /// How many executions each job is charged for so far.
    times: Vec<u32>,
    /// Whether the three dispatch arguments in the header are read by the GPU.
    sized_dispatch: bool,
    /// The start of the constants written from the end of the table.
    payload_start: u32,
    /// The job of a record (source, offset, kind).
    known: std::collections::HashMap<(u32, u32, u32), u32>,
}

/// The upload slot for a packed mesh record's five root constants.
pub(crate) struct MeshPayload(*mut [u32; 5]);

impl MeshPayload {
    /// # Safety
    /// The table's upload memory must still be live and the list must
    /// not have been submitted.
    pub(crate) unsafe fn write(self, words: [u32; 5]) {
        // SAFETY: the caller keeps the reserved mapped slot live.
        unsafe { self.0.write_volatile(words) };
    }
}

impl Table {
    /// A table at `at`, with no job yet.
    ///
    /// # Safety
    /// `at` is [`TABLE`] bytes of mapped upload memory, 4-byte aligned, that
    /// live until the list that reads them is recorded and is not run
    /// before.
    pub(crate) unsafe fn new(at: *mut u8, base: u32, sources: [u64; SOURCES]) -> Table {
        // SAFETY: the caller's.
        unsafe { at.cast::<u32>().write_volatile(0) };
        Table { at: at as usize, base, sources, payload_start: TABLE as u32, ..Table::default() }
    }

    /// Enable the dispatch header before appending the jobs for this list.
    pub(super) fn track_dispatch_size(&mut self) {
        assert!(self.at != 0 && self.times.is_empty());
        // SAFETY: the three words follow the count in the mapped table header.
        unsafe { ((self.at as *mut u8).add(DISPATCH_OFFSET as usize) as *mut [u32; 3]).write_volatile([0, 1, 1]) };
        self.sized_dispatch = true;
    }

    /// The place in the scratch buffer of the record of `kind` at `offset`
    /// of the host copy `id`, once the pass has run: a job of it is added if
    /// there is none. `None` if the pass cannot read that copy or has no
    /// room for another job.
    pub(crate) fn place(&mut self, id: u64, offset: u64, kind: u32) -> Option<u64> {
        let (source, offset) = self.input(id, offset, kind)?;
        let key = (source, offset, kind);
        let table = self.at as *mut u32;
        let base = self.base;
        let place = |i: u32| u64::from(base + i * SLOT);
        if let Some(&i) = self.known.get(&key)
            && self.times[i as usize] < TIMES
        {
            self.times[i as usize] += 1;
            // SAFETY: the job's own word of the table ([`Table::new`]).
            unsafe { table.add(4 + 4 * i as usize).write_volatile(job(source, kind, self.times[i as usize])) };
            return Some(place(i));
        }
        let i = self.append(source, offset, kind, 0)?;
        self.known.insert(key, i);
        Some(place(i))
    }

    /// Adds a record for the mesh signature that also sets root constants.
    /// Calls using the same source can carry different constants and get
    /// distinct scratch slots.
    pub(crate) fn place_mesh(&mut self, id: u64, offset: u64) -> Option<(u64, MeshPayload)> {
        let (source, offset) = self.input(id, offset, MESH)?;
        let payload = self.payload_start.checked_sub(MESH_CONSTANT_BYTES)?;
        let i = self.append(source, offset, MESH, payload)?;
        self.payload_start = payload;
        // SAFETY: append checked that the payload fits after the headers.
        let slot = MeshPayload(unsafe { (self.at as *mut u8).add(payload as usize).cast() });
        // The GPU can read this job even if the draw fails to prepare.
        unsafe { slot.0.write_volatile([0; 5]) };
        Some((u64::from(self.base + i * SLOT), slot))
    }

    fn input(&self, id: u64, offset: u64, kind: u32) -> Option<(u32, u32)> {
        let source = self.sources.iter().position(|&s| s == id)? as u32;
        let offset = u32::try_from(offset).ok().filter(|o| o.is_multiple_of(4))?;
        offset.checked_add(words(kind)? * 4)?;
        Some((source, offset))
    }

    fn append(&mut self, source: u32, offset: u32, kind: u32, payload: u32) -> Option<u32> {
        let i = self.times.len() as u32;
        let end = if payload == 0 { self.payload_start } else { payload };
        if 16 + 16 * (i + 1) > end {
            return None;
        }
        self.times.push(1);
        let table = self.at as *mut u32;
        // SAFETY: there is room for the header before the reserved payloads.
        unsafe {
            let to = table.add(4 + 4 * i as usize);
            to.write_volatile(job(source, kind, 1));
            to.add(1).write_volatile(offset);
            to.add(2).write_volatile(self.base + i * SLOT);
            to.add(3).write_volatile(payload);
            if self.sized_dispatch && i.is_multiple_of(THREADS) {
                table.add(1).write_volatile(i / THREADS + 1);
            }
            table.write_volatile(i + 1);
        }
        Some(i)
    }
}

pub(super) fn make_dispatch_signature(device: &ID3D12Device) -> windows::core::Result<ID3D12CommandSignature> {
    let argument = D3D12_INDIRECT_ARGUMENT_DESC {
        Type: D3D12_INDIRECT_ARGUMENT_TYPE_DISPATCH,
        ..Default::default()
    };
    let desc = D3D12_COMMAND_SIGNATURE_DESC {
        ByteStride: size_of::<D3D12_DISPATCH_ARGUMENTS>() as u32,
        NumArgumentDescs: 1,
        pArgumentDescs: &argument,
        NodeMask: 0,
    };
    let mut signature = None;
    // SAFETY: the argument lives through creation, and only dispatch dimensions are indirect.
    unsafe { device.CreateCommandSignature(&desc, None::<&ID3D12RootSignature>, &mut signature)? };
    signature.ok_or_else(windows::core::Error::empty)
}

/// Records the pass over the table at `jobs` (a host address) into `dst`,
/// which is in state `before` and left in `INDIRECT_ARGUMENT`: after every
/// earlier shader write (the title's argument passes), before what reads
/// the clamped records.
pub(super) fn record(
    c: &Clamp,
    l: &ID3D12GraphicsCommandList,
    (dst, before): (&ID3D12Resource, D3D12_RESOURCE_STATES),
    budget: u64,
    sources: [u64; SOURCES],
    jobs: u64,
    dispatch: Option<(&ID3D12CommandSignature, &ID3D12Resource, u64)>,
) {
    let after = transition(
        dst,
        D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
        D3D12_RESOURCE_STATE_INDIRECT_ARGUMENT,
    );
    // SAFETY: an open list; our root signature and pipeline; live buffers:
    // the sources and the table are read in the common state (promoted).
    unsafe {
        l.ResourceBarrier(&[
            uav_barrier(),
            transition(dst, before, D3D12_RESOURCE_STATE_UNORDERED_ACCESS),
        ]);
        l.SetComputeRootSignature(&c.root);
        l.SetPipelineState(&c.pso);
        for (i, source) in sources.into_iter().enumerate() {
            l.SetComputeRootShaderResourceView(i as u32, source);
        }
        l.SetComputeRootShaderResourceView(SOURCES as u32, jobs);
        l.SetComputeRootUnorderedAccessView(SOURCES as u32 + 1, dst.GetGPUVirtualAddress());
        l.SetComputeRootUnorderedAccessView(SOURCES as u32 + 2, budget);
        if let Some((signature, table, offset)) = dispatch {
            // The mapped upload table stays in GENERIC_READ. The CPU finishes its header before submission.
            l.ExecuteIndirect(signature, 1, table, offset + DISPATCH_OFFSET, None, 0);
        } else {
            l.Dispatch(JOBS.div_ceil(THREADS), 1, 1);
        }
        // Nothing else the pass writes is read before the next full wait
        // (the budget, by the next pass): only the records have to be there.
        l.ResourceBarrier(&[after]);
    }
}
