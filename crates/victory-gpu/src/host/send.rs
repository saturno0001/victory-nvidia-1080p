//! What goes up to copies in the card's memory goes up as it was when its
//! submission was prepared (`VICTORY_SEND_OWN`, on by default; `0`: as
//! before).
//!
//! The sends were copies out of the copies' CPU sides, which the card makes
//! when it comes to the submission. By then later submissions are prepared
//! (two frames of them with `VICTORY_RELAY`), and their refreshes have
//! written the same CPU sides: the earlier submission's shaders then read a
//! later one's bytes. For what the title's CPU writes that is as on the
//! console (it does not write what the card still reads). But the title's
//! own buffer copies are commands in its lists, and those are done by us
//! when a submission is prepared: "a value to a buffer, a draw that reads
//! it" in one submission and the same with another value in the next is
//! ordinary, and both draws read the second value.
//!
//! So each submission's bytes are taken out of the CPU sides into memory of
//! the submission's own when they are taken from the dirty lists, and the
//! card copies them from there. Runs of a few words, which a refresh that
//! sends only what changed makes many of, go as pairs of offset and value,
//! stored by one dispatch per copy; the others as a copy each.

use super::*;
use std::sync::Arc;
use std::sync::atomic::AtomicU64;
use crate::shadow::Shadow;

mod arena;

pub(super) fn own() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_SEND_OWN").is_none_or(|v| v != "0"))
}

/// Runs up to this many bytes go as pairs.
const SHORT: usize = 256;

/// Whether a run of `len` bytes at offset `at` of a copy goes as pairs.
fn short(at: usize, len: usize) -> bool {
    len <= SHORT && at % 4 == 0 && len % 4 == 0
}

/// Whether a run of `len` bytes at offset `at` of a copy in the card's memory
/// is no copy command of its own, but pairs of one dispatch.
pub(crate) fn goes_as_words(at: usize, len: usize) -> bool {
    own() && short(at, len)
}

/// Whether the title's bytes that go in under flights' writes
/// (`Shadow::merge_under_writes`) go in by whole words
/// (`VICTORY_UNDER_WORDS=0`: by the bytes that changed, as before).
///
/// By bytes nearly every run (a float's three low bytes) was a copy command
/// of its own, and a submission with more than 4,096 of them stood until the
/// flights had landed: 4 to 14 ms of a steady frame (session play-1125-0203:
/// "more changed runs than a submission sends up"), for some 20 KB. Whole
/// words are pairs of one dispatch, and are not counted.
///
/// A word is taken to be the title's or the shaders', not shared: where the
/// title changed a byte of a word of which a flight's shader writes another
/// byte, that byte is as it was before the flight. The landing rests on the
/// same ([`crate::shadow::exact_back`]).
pub(crate) fn words_under() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| own() && std::env::var_os("VICTORY_UNDER_WORDS").is_none_or(|v| v != "0"))
}

const SCATTER: &str = r#"
#define RS "RootConstants(num32BitConstants=2, b0), SRV(t0), UAV(u0)"
cbuffer Part : register(b0) { uint at; uint count; };
ByteAddressBuffer pairs : register(t0);
RWByteAddressBuffer card : register(u0);
[RootSignature(RS)]
[numthreads(64, 1, 1)]
void main(uint3 id : SV_DispatchThreadID) {
    if (id.x >= count) return;
    uint2 p = pairs.Load2(at + id.x * 8u);
    card.Store(p.x, p.y);
}
"#;

pub(super) struct Pass {
    pub(super) root: ID3D12RootSignature,
    pub(super) pso: ID3D12PipelineState,
}

fn pass(host: &Host) -> Option<&'static Pass> {
    static PASS: OnceLock<Option<Pass>> = OnceLock::new();
    PASS.get_or_init(|| make_pass(host, SCATTER, "victory: changed words sent to the card")).as_ref()
}

const BATCH_COPY: &str = r#"
#define ROOT "SRV(t0), SRV(t1), UAV(u0)"
ByteAddressBuffer source : register(t0);
ByteAddressBuffer chunks : register(t1);
RWByteAddressBuffer destination : register(u0);
[RootSignature(ROOT)]
[numthreads(256, 1, 1)]
void main(uint3 group : SV_GroupID, uint thread : SV_GroupIndex) {
    const uint3 tile = chunks.Load3(group.x * 12);
    const uint at = thread * 16;
    if (at + 16 <= tile.z) {
        destination.Store4(tile.y + at, source.Load4(tile.x + at));
    } else if (at < tile.z) {
        for (uint r = at; r < tile.z && r < at + 16; r += 4) {
            destination.Store(tile.y + r, source.Load(tile.x + r));
        }
    }
}
"#;

fn batch_pass(host: &Host) -> Option<&'static Pass> {
    crate::asked_for!("VICTORY_SEND_BATCHED_RUNS").then(|| batch_copy_pass(host)).flatten()
}

pub(super) fn batch_copy_pass(host: &Host) -> Option<&'static Pass> {
    static PASS: OnceLock<Option<Pass>> = OnceLock::new();
    PASS.get_or_init(|| make_pass(host, BATCH_COPY, "victory: changed ranges sent to the card")).as_ref()
}

fn make_pass(host: &Host, source: &str, label: &str) -> Option<Pass> {
    let code = compile(source, windows::core::s!("main"), windows::core::s!("cs_5_1")).ok()?;
    // SAFETY: the code lives through the calls; the root signature is
    // inside it.
    unsafe {
        let root: ID3D12RootSignature = host.device.CreateRootSignature(0, &code).ok()?;
        let pso: ID3D12PipelineState = host
            .device
            .CreateComputePipelineState(&D3D12_COMPUTE_PIPELINE_STATE_DESC {
                pRootSignature: std::mem::transmute_copy(&root),
                CS: D3D12_SHADER_BYTECODE {
                    pShaderBytecode: code.as_ptr().cast(),
                    BytecodeLength: code.len(),
                },
                ..Default::default()
            })
            .ok()?;
        name(&pso, || label.into());
        Some(Pass { root, pso })
    }
}

pub(super) fn prepare_auxiliary(host: &Host) -> windows::core::Result<()> {
    if crate::asked_for!("VICTORY_SEND_BATCHED_RUNS") || crate::asked_for!("VICTORY_CARD_GATHER_CONSTANTS") {
        batch_copy_pass(host).ok_or_else(windows::core::Error::empty)?;
    }
    Ok(())
}

/// Memory a submission's sends come from, mapped.
pub(super) struct Memory {
    buffer: ID3D12Resource,
    data: usize,
    size: u64,
    lease: Option<arena::Lease>,
}

impl Memory {
    fn offset(&self) -> u64 {
        self.lease.as_ref().map_or(0, arena::Lease::offset)
    }
}

// SAFETY: D3D12 objects are free-threaded. Each mapping span has one owner.
unsafe impl Send for Memory {}

const ARENA_BYTES: u64 = 32 << 20;

struct UploadArena {
    buffer: ID3D12Resource,
    data: usize,
    free: Arc<Mutex<arena::FreeRanges>>,
}

impl UploadArena {
    fn take(&self, size: u64) -> Option<Memory> {
        let lease = arena::Lease::take(&self.free, size)?;
        Some(Memory {
            buffer: self.buffer.clone(),
            data: self.data + lease.offset() as usize,
            size,
            lease: Some(lease),
        })
    }
}

/// What submissions that have run gave back.
#[derive(Default)]
struct Spare {
    buffers: Vec<Memory>,
    pressure_limit: Option<u64>,
    arena: Option<UploadArena>,
}

impl Spare {
    fn limit(&self) -> u64 {
        kept().min(self.pressure_limit.unwrap_or(u64::MAX))
    }

    fn dedicated_limit(&self) -> u64 {
        self.limit() - if self.arena.is_some() { ARENA_BYTES } else { 0 }
    }

    fn take_arena(&mut self, host: &Host, size: u64, profile: Option<&AllocationSample>) -> Option<Memory> {
        if size > ARENA_BYTES / 2 || self.limit() < 2 * ARENA_BYTES {
            return None;
        }
        let created = self.arena.is_none();
        if created {
            let started = profile.map(|_| std::time::Instant::now());
            let (buffer, data) = host.upload_buffer(ARENA_BYTES)?;
            name(&buffer, || "submission upload arena".into());
            self.arena = Some(UploadArena { buffer, data: data as usize,
                free: Arc::new(Mutex::new(arena::FreeRanges::new(ARENA_BYTES))) });
            let limit = self.dedicated_limit();
            trim_spare(&mut self.buffers, limit);
            ALLOCATED.fetch_add(1, Ordering::Relaxed);
            if let Some((sample, started)) = profile.zip(started) {
                sample.created.fetch_add(1, Ordering::Relaxed);
                sample.nanoseconds.fetch_add(started.elapsed().as_nanos() as u64, Ordering::Relaxed);
            }
        }
        let taken = self.arena.as_ref()?.take(size);
        if let Some(sample) = profile {
            if taken.is_some() {
                ARENA_HITS.fetch_add(1, Ordering::Relaxed);
                if !created {
                    sample.reused.fetch_add(1, Ordering::Relaxed);
                }
            } else {
                ARENA_MISSES.fetch_add(1, Ordering::Relaxed);
            }
        }
        taken
    }

    fn give_back(&mut self, memory: Memory) {
        let limit = self.dedicated_limit();
        if memory.size > limit {
            return;
        }
        self.buffers.push(memory);
        trim_spare(&mut self.buffers, limit);
    }

    fn apply_pressure(&mut self, headroom: Option<u64>, critical: bool) {
        const ENTER: u64 = 1024 << 20;
        const RECOVER: u64 = 1536 << 20;
        // Keep room for two of the largest regular uploads in the scene captures.
        const PRESSURE_KEEP: u64 = 64 << 20;
        let next = match headroom {
            _ if critical => Some(0),
            Some(room) if room <= ENTER || (self.pressure_limit.is_some() && room < RECOVER) => Some(PRESSURE_KEEP),
            Some(_) => None,
            None => self.pressure_limit,
        };
        if next == self.pressure_limit {
            return;
        }
        self.pressure_limit = next;
        if self.limit() < 2 * ARENA_BYTES {
            // In-flight leases keep their resource alive through the existing fence.
            self.arena = None;
        }
        let limit = self.dedicated_limit();
        let released = trim_spare(&mut self.buffers, limit);
        if released != 0 {
            tracing::info!(limit_bytes = limit, released_bytes = released, critical, "idle submission uploads trimmed");
        }
    }
}

static SPARE: Mutex<Spare> = Mutex::new(Spare { buffers: Vec::new(), pressure_limit: None, arena: None });

/// The limit for completed uploads kept for reuse (`VICTORY_SEND_SPARE_MB`).
/// Submissions still on the queue keep their own memory.
fn kept() -> u64 {
    static LIMIT: OnceLock<u64> = OnceLock::new();
    *LIMIT.get_or_init(|| {
        let default = if on_card() { 256 } else { 768 };
        std::env::var("VICTORY_SEND_SPARE_MB")
            .ok()
            .and_then(|mb| mb.parse::<u64>().ok())
            .unwrap_or(default)
            .saturating_mul(1 << 20)
    })
}

/// Whether the memory lies in the card's memory, written by the CPU through
/// the bus (`VICTORY_SEND_BAR=1`): the copies on the card's drawing queue, which
/// nothing overlaps, then cross no bus. In a captured frame they took 5.4 ms of
/// the card's 30 (342 copies), and take 0.4 this way; but filling it takes the
/// submitting thread 8-9 ms a frame instead of 3 (73-93 MB, run card-3 against
/// card-1), so it is a loss while the card waits for that thread: off by
/// default.
fn on_card() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_SEND_BAR").is_some_and(|v| v == "1"))
}

fn upload_capacity(size: u64, compact: bool) -> u64 {
    let minimum = if compact { 1 << 20 } else { 8 << 20 };
    size.max(minimum).next_power_of_two()
}

fn memory(host: &Host, size: u64) -> Option<Memory> {
    let profile = crate::asked_for!("VICTORY_SEND_PROFILE").then(|| {
        let rounded_log = u64::BITS - size.saturating_sub(1).leading_zeros();
        &PROFILE[(rounded_log.saturating_sub(20) as usize).min(PROFILE.len() - 1)]
    });
    {
        let mut spare = SPARE.lock().unwrap_or_else(|e| e.into_inner());
        if crate::asked_for!("VICTORY_SEND_ARENA") && !on_card()
            && let Some(memory) = spare.take_arena(host, size, profile)
        {
            return Some(memory);
        }
        let fit = spare.buffers.iter().enumerate().filter(|(_, m)| m.size >= size).min_by_key(|(_, m)| m.size).map(|(i, _)| i);
        if let Some(i) = fit {
            if let Some(sample) = profile {
                sample.reused.fetch_add(1, Ordering::Relaxed);
            }
            return Some(spare.buffers.swap_remove(i));
        }
    }
    // By doubles, so that the next of about this size finds it: what
    // submissions send differs from frame to frame.
    let started = profile.map(|sample| (sample, std::time::Instant::now()));
    let size = upload_capacity(size, crate::asked_for!("VICTORY_SEND_COMPACT_POOL"));
    let mapped = if on_card() { host.mapped_card_buffer(size, false) } else { None };
    let (buffer, data) = match mapped {
        Some(made) => made,
        None => host.upload_buffer(size)?,
    };
    name(&buffer, || "bytes a submission sends up".into());
    ALLOCATED.fetch_add(1, Ordering::Relaxed);
    if let Some((sample, started)) = started {
        sample.created.fetch_add(1, Ordering::Relaxed);
        sample.nanoseconds.fetch_add(started.elapsed().as_nanos() as u64, Ordering::Relaxed);
    }
    Some(Memory {
        buffer,
        data: data as usize,
        size,
        lease: None,
    })
}

/// The submission has run.
pub(super) fn give_back(memory: Memory) {
    if memory.lease.is_some() {
        return;
    }
    SPARE.lock().unwrap_or_else(|e| e.into_inner()).give_back(memory);
}

/// Adjust completed storage to the latest memory sample. Buffers owned by
/// queued submissions stay with them until completion.
pub(super) fn sweep_idle() {
    if own() {
        let headroom = crate::residency::headroom();
        let critical = crate::residency::pressured() && crate::residency::critical_commit();
        SPARE.lock().unwrap_or_else(|e| e.into_inner()).apply_pressure(headroom, critical);
    }
}

fn trim_spare(spare: &mut Vec<Memory>, limit: u64) -> u64 {
    trim_spare_by_capacity(spare, limit, |memory| memory.size, crate::asked_for!("VICTORY_SEND_KEEP_CLASSES"))
}

fn trim_spare_by_capacity<T>(spare: &mut Vec<T>, limit: u64, capacity: impl Fn(&T) -> u64, keep_classes: bool) -> u64 {
    let total: u64 = spare.iter().map(&capacity).sum();
    if total <= limit {
        return 0;
    }
    let mut bytes = total;
    spare.sort_by_key(&capacity);
    if keep_classes {
        // Keep one of each power-of-two capacity up to half the pool limit.
        // Together these fit, so smaller requests cannot fill every idle slot
        // and displace the buffers needed by larger recurring uploads.
        for index in (0..spare.len()).rev() {
            if bytes <= limit {
                break;
            }
            let size = capacity(&spare[index]);
            let last_of_size = index == 0 || capacity(&spare[index - 1]) != size;
            if size <= limit / 2 && last_of_size {
                continue;
            }
            bytes -= size;
            drop(spare.remove(index));
        }
    }
    while bytes > limit {
        bytes -= capacity(&spare.pop().unwrap());
    }
    total - bytes
}

static ALLOCATED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static ARENA_HITS: AtomicU64 = AtomicU64::new(0);
static ARENA_MISSES: AtomicU64 = AtomicU64::new(0);

struct AllocationSample {
    reused: AtomicU64,
    created: AtomicU64,
    nanoseconds: AtomicU64,
}

/// Request sizes in MiB, rounded up: 1, 2, 4, 8, 16, 32, 64, and larger.
static PROFILE: [AllocationSample; 8] = [const {
    AllocationSample { reused: AtomicU64::new(0), created: AtomicU64::new(0), nanoseconds: AtomicU64::new(0) }
}; 8];

pub(super) fn allocation_profile(frames: f64) {
    if !crate::asked_for!("VICTORY_SEND_PROFILE") {
        return;
    }
    let reused = PROFILE.each_ref().map(|sample| sample.reused.swap(0, Ordering::Relaxed));
    let created = PROFILE.each_ref().map(|sample| sample.created.swap(0, Ordering::Relaxed));
    let ns = PROFILE.iter().map(|sample| sample.nanoseconds.swap(0, Ordering::Relaxed)).sum::<u64>();
    if reused.iter().chain(&created).any(|&count| count != 0) {
        let allocation_ms = ns as f64 / 1e6 / frames.max(1.0);
        let arena_hits = ARENA_HITS.swap(0, Ordering::Relaxed);
        let arena_misses = ARENA_MISSES.swap(0, Ordering::Relaxed);
        tracing::info!(target: "victory_gpu::upload_profile", frames, ?reused, ?created, allocation_ms, arena_hits, arena_misses, "upload buffer allocations");
    }
}

pub(super) fn pool_stats() -> (u64, u64, u64) {
    let spare = SPARE.lock().unwrap_or_else(|e| e.into_inner());
    (spare.buffers.iter().map(|m| m.size).sum(), spare.limit(), ALLOCATED.swap(0, Ordering::Relaxed))
}

/// Since the last frame-rate line: bytes copied, runs copied, words stored,
/// microseconds of taking them out of the CPU sides.
pub(super) static STATS: [std::sync::atomic::AtomicU64; 4] = [const { std::sync::atomic::AtomicU64::new(0) }; 4];

/// One copy's sends: ranges copied (offset in the copy, in the memory,
/// bytes), and its pairs (where in the memory, how many).
struct Copy {
    runs: Vec<(usize, u64, usize)>,
    pairs: (u64, u32),
    batch: Option<(u64, u32)>,
}

pub(super) const COPY_CHUNK_BYTES: usize = 4096;
const MIN_BATCH_RUNS: usize = 12;

/// Batch only disjoint, whole-word writes with addressable raw buffer offsets.
/// The dirty ranges are joined before being split into runs and pairs.
fn batch_groups(runs: &[(usize, u64, usize)]) -> Option<u32> {
    if runs.len() < MIN_BATCH_RUNS {
        return None;
    }
    let mut groups = 0u32;
    let mut previous_end = 0;
    for &(dst, src, len) in runs {
        if dst < previous_end || len == 0 || ((dst as u64 | src | len as u64) & 3) != 0 {
            return None;
        }
        let end = dst.checked_add(len)?;
        u32::try_from(end - 1).ok()?;
        u32::try_from(src.checked_add(len as u64 - 1)?).ok()?;
        previous_end = end;
        groups = groups.checked_add(u32::try_from(len.div_ceil(COPY_CHUNK_BYTES)).ok()?)?;
        if groups > D3D12_CS_DISPATCH_MAX_THREAD_GROUPS_PER_DIMENSION {
            return None;
        }
    }
    Some(groups)
}

/// Where a submission's bytes are taken to.
pub(super) struct Own {
    memory: Memory,
    copies: Vec<Copy>,
}

/// Runs whose pairs are one piece of work.
const RUNS_AT_A_TIME: usize = 4096;

/// Takes what `dirty` sends up out of the CPU sides.
pub(super) fn take(host: &Host, dirty: &[(std::sync::Arc<Shadow>, Vec<(usize, usize)>)]) -> Option<Own> {
    let began = std::time::Instant::now();
    pass(host)?;
    // Runs of whole words of the copy: only those are pairs. (A byte beside
    // them in a word may be the card's.)
    let is_short = |&(a, b): &(usize, usize)| short(a, b - a);
    let mut at = 0u64;
    let mut copies = Vec::with_capacity(dirty.len());
    for (_, ranges) in dirty {
        let mut runs = Vec::new();
        let mut words = 0;
        for &(a, b) in ranges {
            let len = b - a;
            if short(a, len) {
                words += len / 4;
            } else {
                runs.push((a, at, len));
                at += (len as u64).next_multiple_of(16);
            }
        }
        copies.push(Copy { runs, pairs: (at, words as u32), batch: None });
        at += (words as u64 * 8).next_multiple_of(16);
    }
    if batch_pass(host).is_some() {
        for ((shadow, _), copy) in dirty.iter().zip(&mut copies) {
            let Some(groups) = batch_groups(&copy.runs) else { continue };
            // SAFETY: the caller holds the shadow and its live resource.
            let desc = unsafe { shadow.buffer.GetDesc() };
            if desc.Flags.contains(D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS) {
                copy.batch = Some((at, groups));
                at += (u64::from(groups) * 12).next_multiple_of(16);
            }
        }
    }
    if at == 0 {
        return None;
    }
    let memory = memory(host, at)?;
    let mut moves: Vec<(usize, usize, usize)> = Vec::new();
    let mut work: Vec<(usize, &[(usize, usize)], usize)> = Vec::new();
    for ((shadow, ranges), copy) in dirty.iter().zip(&copies) {
        let from = shadow.card_data() as usize;
        moves.extend(copy.runs.iter().map(|&(a, to, n)| (from + a, memory.data + to as usize, n)));
        if let Some((at, _)) = copy.batch {
            let mut record = (memory.data + at as usize) as *mut [u32; 3];
            for &(dst, src, len) in &copy.runs {
                for offset in (0..len).step_by(COPY_CHUNK_BYTES) {
                    let bytes = (len - offset).min(COPY_CHUNK_BYTES);
                    // SAFETY: batch_groups checked offsets and counted one
                    // record for each chunk. The allocation includes them.
                    unsafe {
                        record.write([src as u32 + offset as u32, dst as u32 + offset as u32, bytes as u32]);
                        record = record.add(1);
                    }
                }
            }
        }
        // (80,000 runs of some words a frame: in pieces of work.)
        let mut to = memory.data + copy.pairs.0 as usize;
        for ranges in ranges.chunks(RUNS_AT_A_TIME) {
            let words: usize = ranges.iter().filter(|r| is_short(r)).map(|r| (r.1 - r.0) / 4).sum();
            if words > 0 {
                work.push((from, ranges, to));
                to += words * 8;
            }
        }
    }
    let one = |i: usize| {
        let (from, ranges, to) = work[i];
        let mut to = to as *mut [u32; 2];
        for &(a, b) in ranges.iter().filter(|r| is_short(r)) {
            for offset in (a..b).step_by(4) {
                // SAFETY: inside the copy's mapping (its CPU side, which
                // the thread that asked, and waits, alone writes in these
                // ranges) and inside the memory, which has room for every
                // pair, a piece of work's behind the last one's.
                unsafe {
                    let word = ((from + offset) as *const u32).read_unaligned();
                    to.write([offset as u32, word]);
                    to = to.add(1);
                }
            }
        }
    };
    crate::land::each_under(work.len(), &one);
    STATS[0].fetch_add(moves.iter().map(|m| m.2 as u64).sum(), Ordering::Relaxed);
    STATS[1].fetch_add(moves.len() as u64, Ordering::Relaxed);
    STATS[2].fetch_add(copies.iter().map(|c| u64::from(c.pairs.1)).sum(), Ordering::Relaxed);
    crate::shadow::copy_all(moves);
    STATS[3].fetch_add(began.elapsed().as_micros() as u64, Ordering::Relaxed);
    Some(Own { memory, copies })
}

impl Own {
    /// Records the sends into `list`; the copies that `looked` says are in
    /// `COPY_DEST`, the others in the common state. Those with a "before" are
    /// left readable by compute shaders.
    ///
    /// # Safety
    /// An open list of ours, whose compute state is set anew behind this.
    pub(super) unsafe fn record(
        &self,
        host: &Host,
        list: &ID3D12GraphicsCommandList,
        dirty: &[(std::sync::Arc<Shadow>, Vec<(usize, usize)>)],
        looked: impl Fn(&Shadow) -> bool,
    ) {
        let read = D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE;
        let write = D3D12_RESOURCE_STATE_UNORDERED_ACCESS;
        let dest = D3D12_RESOURCE_STATE_COPY_DEST;
        let offset = self.memory.offset();
        let (mut first, mut last) = (Vec::new(), Vec::new());
        for ((shadow, _), copy) in dirty.iter().zip(&self.copies) {
            if copy.batch.is_none() {
                for &(a, from, n) in &copy.runs {
                    // SAFETY: the caller's; live buffers, ranges inside them.
                    unsafe { list.CopyBufferRegion(&shadow.buffer, a as u64, &self.memory.buffer, offset + from, n as u64) };
                }
            }
            let mut state = (looked(shadow) || (copy.batch.is_none() && !copy.runs.is_empty())).then_some(dest);
            if copy.pairs.1 > 0 || copy.batch.is_some() {
                if let Some(was) = state {
                    first.push(transition(&shadow.buffer, was, write));
                }
                state = Some(write);
            }
            let hashed = shadow.card_sides().is_some_and(|(_, before, _)| before.is_some());
            if let Some(was) = state
                && hashed
                && (!copy.runs.is_empty() || copy.pairs.1 > 0)
            {
                last.push(transition(&shadow.buffer, was, read));
            }
        }
        // SAFETY: the caller's; live objects.
        unsafe {
            if !first.is_empty() {
                list.ResourceBarrier(&first);
            }
            if self.copies.iter().any(|copy| copy.batch.is_some()) {
                let pass = batch_pass(host).expect("batch pipeline prepared before staging");
                let buffer = self.memory.buffer.GetGPUVirtualAddress() + offset;
                list.SetComputeRootSignature(&pass.root);
                list.SetPipelineState(&pass.pso);
                list.SetComputeRootShaderResourceView(0, buffer);
                for ((shadow, _), copy) in dirty.iter().zip(&self.copies) {
                    if let Some((at, groups)) = copy.batch {
                        list.SetComputeRootShaderResourceView(1, buffer + at);
                        list.SetComputeRootUnorderedAccessView(2, shadow.buffer.GetGPUVirtualAddress());
                        list.Dispatch(groups, 1, 1);
                    }
                }
            }
            // Runs and pairs come from disjoint dirty ranges of each copy.
            if let Some(pass) = pass(host)
                && self.copies.iter().any(|c| c.pairs.1 > 0)
            {
                list.SetComputeRootSignature(&pass.root);
                list.SetPipelineState(&pass.pso);
                list.SetComputeRootShaderResourceView(1, self.memory.buffer.GetGPUVirtualAddress() + offset);
                for ((shadow, _), copy) in dirty.iter().zip(&self.copies).filter(|(_, c)| c.pairs.1 > 0) {
                    list.SetComputeRootUnorderedAccessView(2, shadow.buffer.GetGPUVirtualAddress());
                    const MOST: u32 = 64 * D3D12_CS_DISPATCH_MAX_THREAD_GROUPS_PER_DIMENSION;
                    let (at, words) = copy.pairs;
                    let mut done = 0;
                    while done < words {
                        let n = (words - done).min(MOST);
                        let constants = [at as u32 + done * 8, n];
                        list.SetComputeRoot32BitConstants(0, 2, constants.as_ptr().cast(), 0);
                        list.Dispatch(n.div_ceil(64), 1, 1);
                        done += n;
                    }
                }
            }
            if !last.is_empty() {
                list.ResourceBarrier(&last);
            }
        }
    }

    /// The memory, to be kept until the submission has run.
    pub(super) fn memory(self) -> Memory {
        self.memory
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trim_keeps_a_buffer_of_each_regular_size_when_they_fit() {
        const MIB: u64 = 1 << 20;
        let mut sizes = [1, 2, 4, 8, 8, 8, 8, 16, 32].map(|size| size * MIB).to_vec();
        assert_eq!(trim_spare_by_capacity(&mut sizes, 64 * MIB, |size| *size, true), 24 * MIB);
        assert_eq!(sizes, [1, 2, 4, 8, 16, 32].map(|size| size * MIB));
        sizes.push(64 * MIB);
        assert_eq!(trim_spare_by_capacity(&mut sizes, 64 * MIB, |size| *size, true), 64 * MIB);
        assert_eq!(trim_spare_by_capacity(&mut sizes, 0, |size| *size, true), 63 * MIB);
        assert!(sizes.is_empty());
    }

    #[test]
    fn compact_upload_capacity_fits_small_requests_and_preserves_large_classes() {
        const MIB: u64 = 1 << 20;
        assert_eq!(upload_capacity(512, false), 8 * MIB);
        assert_eq!(upload_capacity(512, true), MIB);
        assert_eq!(upload_capacity(MIB + 1, true), 2 * MIB);
        assert_eq!(upload_capacity(5 * MIB, true), 8 * MIB);
        assert_eq!(upload_capacity(9 * MIB, true), 16 * MIB);
    }

    #[test]
    fn copy_batch_checks_overlaps_alignment_and_dispatch_limits() {
        let mut runs: Vec<_> = (0..MIN_BATCH_RUNS)
            .map(|i| (i * 8192, (i * 8192) as u64, 4100))
            .collect();
        assert_eq!(batch_groups(&runs), Some(24));
        assert_eq!(batch_groups(&runs[1..]), None);
        runs[0].2 = 8196;
        assert_eq!(batch_groups(&runs), None);
        runs[0].2 = 4099;
        assert_eq!(batch_groups(&runs), None);
        runs[0].2 = 4100;
        let last = runs.last_mut().unwrap();
        last.1 = u64::from(u32::MAX) + 1;
        assert_eq!(batch_groups(&runs), None);
        let last = runs.last_mut().unwrap();
        last.1 = 0;
        last.2 = COPY_CHUNK_BYTES * D3D12_CS_DISPATCH_MAX_THREAD_GROUPS_PER_DIMENSION as usize;
        assert_eq!(batch_groups(&runs), None);
    }

    #[test]
    #[ignore = "uses a real D3D12 device"]
    fn copy_batch_sends_exact_bytes_alongside_word_scatter() {
        const SIZE: usize = 128 * 1024;
        let host = host().expect("D3D12 device");
        let (initial, initial_bytes) = host.upload_buffer(SIZE as u64).expect("initial bytes");
        let mut data: Vec<u8> = (0..SIZE).map(|i| (i.wrapping_mul(11407) ^ (i / 131)) as u8).collect();
        let mut ranges: Vec<_> = (0..MIN_BATCH_RUNS).map(|i| {
            let start = i * 8192 + 4;
            (start, start + 4100 + 4 * (i % 4))
        }).collect();
        ranges.push((SIZE - 32, SIZE - 20));
        let mut expected = vec![0xa7u8; SIZE];
        for &(lo, hi) in &ranges {
            expected[lo..hi].copy_from_slice(&data[lo..hi]);
        }
        let shadow = Shadow::send_test_copy(host.uav_buffer(SIZE as u64).unwrap(), &mut data);
        let dirty = [(shadow.clone(), ranges)];
        let prefix = crate::asked_for!("VICTORY_SEND_ARENA").then(|| memory(host, 512).expect("reserved prefix"));
        let own = take(host, &dirty).expect("upload plan");
        let expected_batch = crate::asked_for!("VICTORY_SEND_BATCHED_RUNS").then_some(24);
        assert_eq!(own.copies[0].batch.map(|(_, count)| count), expected_batch);
        assert_eq!(own.copies[0].pairs.1, 3);
        if let Some(prefix) = &prefix {
            assert_eq!(own.memory.offset(), 512);
            assert_eq!(own.memory.buffer.as_raw(), prefix.buffer.as_raw());
        }
        let read_heap = D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_READBACK, ..Default::default() };
        let mut readback: Option<ID3D12Resource> = None;
        let list = host.new_list().unwrap();
        // SAFETY: live resources, an open list and in-bounds transfers.
        unsafe {
            std::ptr::write_bytes(initial_bytes, 0xa7, SIZE);
            let description = D3D12_RESOURCE_DESC {
                Flags: D3D12_RESOURCE_FLAG_NONE,
                ..shadow.buffer.GetDesc()
            };
            host.device.CreateCommittedResource(
                &read_heap, D3D12_HEAP_FLAG_NONE, &description, D3D12_RESOURCE_STATE_COPY_DEST, None,
                &mut readback,
            ).unwrap();
            let back = readback.as_ref().unwrap();
            list.list.CopyBufferRegion(&shadow.buffer, 0, &initial, 0, SIZE as u64);
            own.record(host, &list.list, &dirty, |_| true);
            list.list.ResourceBarrier(&[transition(
                &shadow.buffer, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_COPY_SOURCE,
            )]);
            list.list.CopyBufferRegion(back, 0, &shadow.buffer, 0, SIZE as u64);
        }
        list.close();
        host.execute(&[&list]);
        let back = readback.unwrap();
        let mut mapped = std::ptr::null_mut();
        // SAFETY: the submission is complete, and the read range is the
        // buffer we allocated above.
        unsafe {
            host.device.GetDeviceRemovedReason().unwrap();
            back.Map(0, Some(&D3D12_RANGE { Begin: 0, End: SIZE }), Some(&mut mapped)).unwrap();
            let bytes = std::slice::from_raw_parts(mapped.cast::<u8>(), SIZE);
            let first_difference = bytes.iter().zip(expected).position(|(&a, b)| a != b);
            back.Unmap(0, Some(&D3D12_RANGE::default()));
            assert_eq!(first_difference, None);
        }
    }

    #[test]
    fn trims_finished_upload_buffers_largest_first() {
        let Some(host) = crate::host::host() else { return };
        const MIB: u64 = 1 << 20;
        let mut spare: Vec<_> = [8, 32, 16, 8]
            .into_iter()
            .map(|mb| memory(host, mb * MIB).unwrap())
            .collect();
        let in_flight = memory(host, 32 * MIB).unwrap();

        trim_spare(&mut spare, 32 * MIB);
        assert_eq!(spare.iter().map(|memory| memory.size / MIB).collect::<Vec<_>>(), [8, 8, 16]);
        trim_spare(&mut spare, 24 * MIB);
        assert_eq!(spare.iter().map(|memory| memory.size / MIB).collect::<Vec<_>>(), [8, 8]);
        trim_spare(&mut spare, 0);
        assert!(spare.is_empty());
        assert_eq!(in_flight.size, 32 * MIB);
    }

    #[test]
    #[ignore = "uses real D3D12 upload buffers"]
    fn memory_pressure_trims_idle_and_late_returned_uploads() {
        const MIB: u64 = 1 << 20;
        assert!(kept() >= 176 * MIB, "run without a low VICTORY_SEND_SPARE_MB");
        let host = host().expect("D3D12 device");
        let mut spare = Spare::default();
        for size in [16, 32, 128] {
            spare.give_back(memory(host, size * MIB).unwrap());
        }
        let in_flight = memory(host, 64 * MIB).unwrap();
        let gpu_address = unsafe { in_flight.buffer.GetGPUVirtualAddress() };
        let idle = |pool: &Spare| pool.buffers.iter().map(|buffer| buffer.size / MIB).sum::<u64>();

        spare.apply_pressure(Some(1600 * MIB), false);
        assert_eq!(idle(&spare), 176);
        spare.apply_pressure(Some(825 * MIB), false);
        assert_eq!(idle(&spare), 48, "release the large idle buffer at low headroom");
        spare.apply_pressure(Some(1200 * MIB), false);
        assert_eq!(spare.limit(), 64 * MIB, "avoid cycling the limit as pressure fluctuates");
        assert_eq!(unsafe { in_flight.buffer.GetGPUVirtualAddress() }, gpu_address);
        spare.give_back(in_flight);
        assert_eq!(idle(&spare), 48, "also trim a buffer returned after the sweep");

        spare.apply_pressure(Some(825 * MIB), true);
        assert!(spare.buffers.is_empty());
        spare.give_back(memory(host, 8 * MIB).unwrap());
        assert!(spare.buffers.is_empty(), "critical commit keeps no idle upload buffers");
        spare.apply_pressure(Some(1600 * MIB), false);
        spare.give_back(memory(host, 128 * MIB).unwrap());
        assert_eq!(idle(&spare), 128);
    }
}
