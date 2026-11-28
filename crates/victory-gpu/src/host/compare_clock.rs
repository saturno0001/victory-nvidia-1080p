//! GPU timestamps for the hash comparisons at the end of a submission.

use std::sync::OnceLock;
use std::time::Instant;

use windows::Win32::Graphics::Direct3D12::*;

use super::{CardRange, Host};

const WIDE: u32 = 2048;
const MAX_WIDE: usize = 4;
const QUERIES: u32 = 2 * (MAX_WIDE as u32 + 1);

pub(super) struct Sample {
    heap: ID3D12QueryHeap,
    back: ID3D12Resource,
    frequency: u64,
    frame: u64,
    ranges: Vec<Range>,
}

struct Range {
    address: u64,
    bytes: u64,
    first: u32,
    pieces: u32,
    mode: u32,
}

pub(super) fn take(host: &Host, pool: &mut Vec<Sample>, ranges: &[CardRange]) -> Option<Sample> {
    static RUN: OnceLock<Option<(Instant, std::ops::Range<u64>)>> = OnceLock::new();
    let (began, window) = RUN.get_or_init(|| {
        if !crate::switch::on("VICTORY_CARD_COMPARE_TIMING") {
            return None;
        }
        let seconds = |name, default| {
            std::env::var(name).ok().and_then(|s| s.parse::<u64>().ok()).unwrap_or(default)
        };
        let from = seconds("VICTORY_CARD_COMPARE_FROM", 0);
        let len = seconds("VICTORY_CARD_COMPARE_FOR", u64::MAX);
        Some((Instant::now(), from..from.saturating_add(len)))
    }).as_ref()?;
    let frame = crate::frame::current();
    if !window.contains(&began.elapsed().as_secs())
        || !frame.is_multiple_of(8)
        || !ranges.iter().any(|r| r.compared && r.span.pieces >= WIDE)
    {
        return None;
    }
    let mut sample = pool.pop().or_else(|| Sample::new(host))?;
    sample.frame = frame;
    Some(sample)
}

impl Sample {
    fn new(host: &Host) -> Option<Self> {
        // SAFETY: a bounded timestamp heap on the direct queue's device.
        let (heap, frequency) = unsafe {
            let mut heap = None;
            host.device.CreateQueryHeap(&D3D12_QUERY_HEAP_DESC {
                Type: D3D12_QUERY_HEAP_TYPE_TIMESTAMP,
                Count: QUERIES,
                ..Default::default()
            }, &mut heap).ok()?;
            (heap?, host.queue.GetTimestampFrequency().ok()?)
        };
        let back = host.read_back_buffer(u64::from(QUERIES) * 8)?;
        Some(Self { heap, back, frequency, frame: 0, ranges: Vec::with_capacity(MAX_WIDE) })
    }

    /// # Safety
    /// An open list, submitted on the direct queue before this sample is read.
    pub(super) unsafe fn start(&self, list: &ID3D12GraphicsCommandList) {
        unsafe { list.EndQuery(&self.heap, D3D12_QUERY_TYPE_TIMESTAMP, 0) };
    }

    /// # Safety
    /// See start. Each returned query slot must be closed with after.
    pub(super) unsafe fn before(&mut self, list: &ID3D12GraphicsCommandList, r: &CardRange, mode: u32) -> Option<u32> {
        if r.span.pieces < WIDE || self.ranges.len() == MAX_WIDE {
            return None;
        }
        let slot = 2 + 2 * self.ranges.len() as u32;
        let (address, bytes) = r.shadow.span();
        self.ranges.push(Range { address, bytes, first: r.span.first, pieces: r.span.pieces, mode });
        unsafe { list.EndQuery(&self.heap, D3D12_QUERY_TYPE_TIMESTAMP, slot) };
        Some(slot)
    }

    /// # Safety
    /// An open list and the slot returned by before on that list.
    pub(super) unsafe fn after(&self, list: &ID3D12GraphicsCommandList, slot: u32) {
        unsafe { list.EndQuery(&self.heap, D3D12_QUERY_TYPE_TIMESTAMP, slot + 1) };
    }

    /// # Safety
    /// See start. All started query pairs must have been ended.
    pub(super) unsafe fn resolve(&self, list: &ID3D12GraphicsCommandList) {
        let count = 2 + 2 * self.ranges.len() as u32;
        unsafe {
            list.EndQuery(&self.heap, D3D12_QUERY_TYPE_TIMESTAMP, 1);
            list.ResolveQueryData(&self.heap, D3D12_QUERY_TYPE_TIMESTAMP, 0, count, &self.back, 0);
        }
    }

    /// Called at the submission's fence in card_done, before reuse.
    pub(super) fn read(mut self) -> Self {
        let words = 2 + self.ranges.len() * 2;
        let mut data = std::ptr::null_mut();
        let read = D3D12_RANGE { Begin: 0, End: words * 8 };
        // SAFETY: card_done runs after the resolve has completed. The
        // readback holds exactly the query results for this sample.
        unsafe {
            if self.back.Map(0, Some(&read), Some(&mut data)).is_ok() {
                let times = std::slice::from_raw_parts(data.cast::<u64>(), words);
                let duration = |start: u64, end: u64| {
                    end.checked_sub(start).filter(|&ticks| ticks > 0 && self.frequency > 0)
                        .map(|ticks| ticks as f64 * 1000.0 / self.frequency as f64)
                };
                if let Some(total_ms) = duration(times[0], times[1]) {
                    let frame = self.frame;
                    for (range, pair) in self.ranges.iter().zip(times[2..].chunks_exact(2)) {
                        if let Some(gpu_ms) = duration(pair[0], pair[1]) {
                            tracing::info!(
                                frame, address = format_args!("{:#x}", range.address),
                                bytes = range.bytes, first = range.first, pieces = range.pieces,
                                mode = range.mode, gpu_ms, total_ms,
                                gpu_begin = pair[0], gpu_end = pair[1], frequency = self.frequency,
                                "wide card comparison"
                            );
                        }
                    }
                }
                self.back.Unmap(0, Some(&D3D12_RANGE { Begin: 0, End: 0 }));
            }
        }
        self.ranges.clear();
        self
    }
}
