//! Measures native occlusion and optionally supplies the title with those results.
//! A private heap belongs to one host list, whose fence also protects its readback.

use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::sync::atomic::{AtomicU64, Ordering::{Acquire, Relaxed, Release}};
use windows::Win32::Graphics::Direct3D12::*;

use crate::host::Host;

/// This bound is per physical list, not per frame or title heap. Excess queries
/// keep their normal emulated result and are counted as skipped.
const CAPACITY: u32 = 256;
type Key = (usize, u32);

pub(crate) const VISIBLE: u64 = 1 << 20;

pub(crate) struct Mailbox {
    values: Mutex<Box<[Option<u64>]>>,
    pub(crate) count: u32,
}

impl Mailbox {
    fn new(count: u32) -> Self {
        Self { values: Mutex::new(vec![None; count as usize].into_boxed_slice()), count }
    }
}

fn registry() -> &'static Mutex<HashMap<usize, Weak<Mailbox>>> {
    static HEAPS: OnceLock<Mutex<HashMap<usize, Weak<Mailbox>>>> = OnceLock::new();
    HEAPS.get_or_init(|| Mutex::new(HashMap::new()))
}

pub(super) fn register(key: usize, count: u32) -> Arc<Mailbox> {
    let mailbox = Arc::new(Mailbox::new(count));
    registry().lock().unwrap_or_else(|e| e.into_inner()).insert(key, Arc::downgrade(&mailbox));
    mailbox
}

pub(super) fn unregister(key: usize) {
    registry().lock().unwrap_or_else(|e| e.into_inner()).remove(&key);
}

pub(crate) fn lookup(key: usize) -> Option<Arc<Mailbox>> {
    registry().lock().unwrap_or_else(|e| e.into_inner()).get(&key)?.upgrade()
}

#[derive(Debug)]
pub(crate) struct Output(Box<[AtomicU64]>);

impl Output {
    pub(crate) fn new(count: u32) -> Self {
        Self((0..count).map(|_| AtomicU64::new(VISIBLE)).collect())
    }

    pub(crate) fn load(&self, index: usize) -> u64 {
        self.0[index].load(Acquire)
    }
}

/// Replay after the fence in command order. A begin, or an end with no
/// usable native sample, invalidates the previous value for that index.
pub(crate) enum Event {
    Mark(Arc<Mailbox>, u32, Option<u32>),
    Resolve(Arc<Mailbox>, u32, Arc<Output>),
}

impl Event {
    pub(crate) fn land(&self, samples: &[Option<u64>]) {
        match self {
            Self::Mark(heap, index, slot) => {
                let value = slot.and_then(|slot| samples.get(slot as usize).copied().flatten());
                heap.values.lock().unwrap_or_else(|e| e.into_inner())[*index as usize] = value;
            }
            Self::Resolve(heap, first, out) => {
                let values = heap.values.lock().unwrap_or_else(|e| e.into_inner());
                let mut real = 0;
                let mut zero = 0;
                for (dst, &value) in out.0.iter().zip(&values[*first as usize..]) {
                    real += u64::from(value.is_some());
                    zero += u64::from(value == Some(0));
                    dst.store(value.unwrap_or(VISIBLE), Release);
                }
                add(Metric::Forwarded, real);
                add(Metric::ForwardedZero, zero);
                add(Metric::Fallback, out.0.len() as u64 - real);
            }
        }
    }
}

struct Entry {
    key: Key,
    ended: bool,
}

#[derive(Default)]
struct Recording {
    entries: Vec<Entry>,
    closed: bool,
}

impl Recording {
    fn begin(&mut self, key: Key, limit: u32) -> Option<u32> {
        let slot = self.entries.len() as u32;
        if self.closed || slot >= limit || self.entries.iter().rev().any(|e| e.key == key && !e.ended) {
            return None;
        }
        self.entries.push(Entry { key, ended: false });
        Some(slot)
    }

    fn end(&mut self, key: Key) -> Option<u32> {
        if self.closed {
            return None;
        }
        let slot = self.entries.iter().rposition(|e| e.key == key && !e.ended)?;
        self.entries[slot].ended = true;
        Some(slot as u32)
    }

    fn open_slots(&self) -> impl Iterator<Item = u32> + '_ {
        self.entries.iter().enumerate().filter_map(|(i, e)| (!e.ended).then_some(i as u32))
    }

    /// See only the latest generation at each requested title index. If
    /// that generation is open, an older result cannot stand in for it.
    fn covered(&self, heap: usize, range: Range<u32>) -> u64 {
        let mut seen = HashSet::new();
        self.entries.iter().rev().filter(|e| {
            e.key.0 == heap && range.contains(&e.key.1) && seen.insert(e.key.1) && e.ended
        }).count() as u64
    }
}

pub(crate) struct Probe {
    heap: ID3D12QueryHeap,
    readback: ID3D12Resource,
    recording: Recording,
}

#[derive(Default)]
struct Sample {
    total: u64,
    zero: u64,
    largest: u64,
}

impl Probe {
    pub(crate) fn new(host: &Host) -> Option<Self> {
        let mut heap = None;
        let desc = D3D12_QUERY_HEAP_DESC {
            Type: D3D12_QUERY_HEAP_TYPE_OCCLUSION,
            Count: CAPACITY,
            NodeMask: 0,
        };
        // SAFETY: a description and output for this host device.
        unsafe { host.device.CreateQueryHeap(&desc, &mut heap) }.ok()?;
        Some(Self {
            heap: heap?,
            readback: host.read_back_buffer(u64::from(CAPACITY) * 8)?,
            recording: Recording::default(),
        })
    }

    pub(crate) fn begin(&mut self, list: &ID3D12GraphicsCommandList, key: Key) {
        let Some(slot) = self.recording.begin(key, CAPACITY) else {
            add(Metric::SkippedBegin, 1);
            return;
        };
        // SAFETY: an open direct list, private heap and new in-range index.
        unsafe { list.BeginQuery(&self.heap, D3D12_QUERY_TYPE_OCCLUSION, slot) };
        add(Metric::Begun, 1);
    }

    pub(crate) fn end(&mut self, list: &ID3D12GraphicsCommandList, key: Key) -> Option<u32> {
        let Some(slot) = self.recording.end(key) else {
            unmatched_end();
            return None;
        };
        // SAFETY: this index began on the same direct list and is still open.
        unsafe { list.EndQuery(&self.heap, D3D12_QUERY_TYPE_OCCLUSION, slot) };
        add(Metric::Ended, 1);
        Some(slot)
    }

    pub(crate) fn covered(&self, heap: usize, first: u32, count: u32) -> u64 {
        first.checked_add(count).map_or(0, |end| self.recording.covered(heap, first..end))
    }

    pub(crate) fn close(&mut self, list: &ID3D12GraphicsCommandList) {
        if self.recording.closed || self.recording.entries.is_empty() {
            return;
        }
        let mut split = 0;
        // SAFETY: all these indices began on this open list. Complete any
        // that would otherwise straddle a cut. Their samples are ignored.
        unsafe {
            for slot in self.recording.open_slots() {
                list.EndQuery(&self.heap, D3D12_QUERY_TYPE_OCCLUSION, slot);
                split += 1;
            }
            list.ResolveQueryData(
                &self.heap,
                D3D12_QUERY_TYPE_OCCLUSION,
                0,
                self.recording.entries.len() as u32,
                &self.readback,
                0,
            );
        }
        self.recording.closed = true;
        add(Metric::Split, split);
    }

    pub(crate) fn reset(&mut self) {
        self.recording.entries.clear();
        self.recording.closed = false;
    }

    fn sample(&self, values: &mut [Option<u64>]) -> Option<Sample> {
        let mut data = std::ptr::null_mut();
        let range = D3D12_RANGE { Begin: 0, End: self.recording.entries.len() * 8 };
        // SAFETY: only after the host list's execution fence. Its private
        // readback buffer was resolved from zero with eight bytes per index.
        unsafe { self.readback.Map(0, Some(&range), Some(&mut data)) }.ok()?;
        let mut sample = Sample::default();
        if !data.is_null() {
            for (i, entry) in self.recording.entries.iter().enumerate() {
                if entry.ended {
                    // SAFETY: the mapping covers the resolved indices.
                    let value = unsafe { data.cast::<u64>().add(i).read_unaligned() };
                    if let Some(slot) = values.get_mut(i) {
                        *slot = Some(value);
                    }
                    sample.total += 1;
                    sample.zero += u64::from(value == 0);
                    sample.largest = sample.largest.max(value);
                }
            }
        }
        // SAFETY: the successful mapping above was read only.
        unsafe { self.readback.Unmap(0, Some(&D3D12_RANGE { Begin: 0, End: 0 })) };
        (!data.is_null()).then_some(sample)
    }

    pub(crate) fn collect(&self, delivery: bool) -> Vec<Option<u64>> {
        if !self.recording.closed {
            return Vec::new();
        }
        let mut values = if delivery { vec![None; self.recording.entries.len()] } else { Vec::new() };
        if let Some(sample) = self.sample(&mut values) {
            add(Metric::Sampled, sample.total);
            add(Metric::Zero, sample.zero);
            COUNTS[Metric::Largest as usize].fetch_max(sample.largest, Relaxed);
        } else {
            add(Metric::MapFailed, 1);
        }
        values
    }
}

pub(crate) fn enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| crate::switch::on("VICTORY_OCCLUSION_PROBE") || forwarding())
}

pub(crate) fn forwarding() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| crate::switch::on("VICTORY_OCCLUSION_RESULTS"))
}

#[repr(usize)]
enum Metric {
    Begun,
    Ended,
    SkippedBegin,
    UnpairedEnd,
    Split,
    Requested,
    SameList,
    Sampled,
    Zero,
    AllocationFailed,
    MapFailed,
    Forwarded,
    ForwardedZero,
    Fallback,
    Largest,
}

static COUNTS: [AtomicU64; Metric::Largest as usize + 1] =
    [const { AtomicU64::new(0) }; Metric::Largest as usize + 1];

fn add(field: Metric, n: u64) {
    COUNTS[field as usize].fetch_add(n, Relaxed);
}

pub(crate) fn unmatched_end() {
    add(Metric::UnpairedEnd, 1);
}

pub(crate) fn allocation_failed() {
    add(Metric::AllocationFailed, 1);
}

pub(crate) fn resolve_requested(count: u32, same_list: u64) {
    add(Metric::Requested, u64::from(count));
    add(Metric::SameList, same_list);
}

pub(crate) fn log() {
    if !enabled() || !tracing::enabled!(target: "victory_gpu::occlusion_probe", tracing::Level::DEBUG) {
        return;
    }
    let [begun, ended, skipped_begin, unmatched_end, split, requested, same_list,
        sampled, zero, allocation_failed, map_failed, forwarded, forwarded_zero, fallback, largest] =
        COUNTS.each_ref().map(|value| value.swap(0, Relaxed));
    tracing::debug!(
        target: "victory_gpu::occlusion_probe",
        begun, ended, skipped_begin, unmatched_end, split, requested, same_list,
        sampled, zero, allocation_failed, map_failed, forwarded, forwarded_zero, fallback, largest,
        "native occlusion probe"
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_completed_results_in_execution_order() {
        let heap = Arc::new(Mailbox::new(2));
        let other = Arc::new(Mailbox::new(2));
        let earlier = Arc::new(Output::new(2));
        let after_reuse = Arc::new(Output::new(2));
        let isolated = Arc::new(Output::new(2));
        Event::Mark(Arc::clone(&heap), 0, Some(0)).land(&[Some(0)]);
        Event::Resolve(Arc::clone(&heap), 0, Arc::clone(&earlier)).land(&[]);
        Event::Mark(Arc::clone(&heap), 0, None).land(&[]);
        Event::Mark(Arc::clone(&heap), 1, Some(0)).land(&[Some(42)]);
        Event::Resolve(heap, 0, Arc::clone(&after_reuse)).land(&[]);
        Event::Resolve(other, 0, Arc::clone(&isolated)).land(&[]);
        assert_eq!([earlier.load(0), earlier.load(1)], [0, VISIBLE]);
        assert_eq!([after_reuse.load(0), after_reuse.load(1)], [VISIBLE, 42]);
        assert_eq!([isolated.load(0), isolated.load(1)], [VISIBLE, VISIBLE]);
    }

    #[test]
    fn tracks_query_generations_in_their_own_recording() {
        let mut recording = Recording::default();
        assert_eq!(recording.begin((1, 7), 3), Some(0));
        assert_eq!(recording.begin((1, 7), 3), None);
        assert_eq!(recording.end((2, 7)), None);
        assert_eq!(recording.begin((2, 7), 3), Some(1));
        assert_eq!(recording.end((1, 7)), Some(0));
        assert_eq!(recording.covered(1, 6..9), 1);
        assert_eq!(recording.covered(2, 6..9), 0);

        assert_eq!(recording.begin((1, 7), 3), Some(2));
        assert_eq!(recording.covered(1, 6..9), 0);
        assert_eq!(recording.begin((1, 8), 3), None);
        assert_eq!(recording.end((1, 7)), Some(2));
        assert_eq!(recording.covered(1, 6..9), 1);
        assert_eq!(recording.open_slots().collect::<Vec<_>>(), [1]);
        assert_eq!(Recording::default().end((2, 7)), None);
    }

    #[test]
    fn delivers_native_zero_to_a_separate_list() {
        let host = crate::host::host().expect("a host GPU");
        let heap = Arc::new(Mailbox::new(2));
        let producer = host.new_list().expect("a direct list");
        producer.occlusion_delivery_mark(Arc::clone(&heap), 0, true);
        producer.occlusion_delivery_mark(Arc::clone(&heap), 0, false);
        assert!(!producer.untouched());
        producer.close();
        host.execute(&[&producer]);

        let consumer = host.new_list().expect("a direct list");
        let mut output = [u64::MAX; 2];
        consumer.defer_occlusion_results(heap, 0, 2, output.as_mut_ptr() as usize);
        consumer.close();
        host.execute(&[&consumer]);
        assert_eq!(output, [0, VISIBLE]);
        assert_eq!(host.log_messages(), None);
    }

    #[test]
    fn reads_empty_host_queries_and_ignores_the_split_ones() {
        let host = crate::host::host().expect("a host GPU");
        let list = host.new_list().expect("a direct list");
        let mut probe = Probe::new(host).expect("an occlusion heap and readback buffer");
        probe.begin(&list.list, (1, 7));
        probe.end(&list.list, (1, 7));
        probe.begin(&list.list, (1, 8));
        probe.close(&list.list);
        list.close();
        assert_eq!(host.log_messages(), None);
        host.execute(&[&list]);
        let sample = probe.sample(&mut []).expect("resolve is readable after the fence");
        assert_eq!((sample.total, sample.zero, sample.largest), (1, 1, 0));
        assert_eq!(host.log_messages(), None);
    }
}
