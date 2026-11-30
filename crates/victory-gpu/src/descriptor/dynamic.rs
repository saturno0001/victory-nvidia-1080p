use std::collections::{BTreeMap, BTreeSet};

pub(super) struct DynamicSlots {
    capacity: u32,
    free: u32,
    space: Space,
    loading: Loading,
}

enum Space {
    Ring { cursor: usize, taken: Vec<bool>, too_long: usize },
    BestFit(FreeRuns),
}

#[derive(Clone, Copy)]
enum Loading {
    Off,
    WaitingForPeak,
    LastPeak(u64),
}

impl DynamicSlots {
    pub(super) fn new(capacity: u32, best_fit: bool) -> Self {
        let space = if best_fit {
            let mut runs = FreeRuns::default();
            runs.insert(0, capacity);
            Space::BestFit(runs)
        } else {
            Space::Ring { cursor: 0, taken: vec![false; capacity as usize], too_long: usize::MAX }
        };
        Self { capacity, free: capacity, space, loading: Loading::Off }
    }

    pub(super) fn new_loading(capacity: u32) -> Self {
        let mut slots = Self::new(capacity, true);
        slots.loading = Loading::WaitingForPeak;
        slots
    }

    /// Switch once the loading burst has passed. Only the allocator's
    /// metadata changes. Descriptors still held by lists stay at their indices.
    pub(super) fn advance_loading(&mut self, frame: impl FnOnce() -> u64) -> bool {
        const CALM_FRAMES: u64 = 120;
        if matches!(self.loading, Loading::Off) {
            return false;
        }
        if self.free <= self.capacity / 8 {
            self.loading = Loading::LastPeak(frame());
            return false;
        }
        let Loading::LastPeak(peak) = self.loading else { return false; };
        if self.free < self.capacity / 4 || frame().saturating_sub(peak) < CALM_FRAMES {
            return false;
        }
        let Space::BestFit(runs) = &self.space else { unreachable!("loading uses the best fit"); };
        let mut taken = vec![true; self.capacity as usize];
        for (&start, &len) in &runs.by_start {
            taken[start as usize..(start + len) as usize].fill(false);
        }
        let cursor = runs.by_size.last().map_or(0, |&(_, start)| start as usize);
        self.space = Space::Ring { cursor, taken, too_long: usize::MAX };
        self.loading = Loading::Off;
        true
    }

    pub(super) fn free(&self) -> u32 {
        self.free
    }

    #[cfg(any(feature = "diagnostics", test))]
    pub(super) fn taken(&self, index: u32) -> Option<bool> {
        if index >= self.capacity {
            return None;
        }
        Some(match &self.space {
            Space::Ring { taken, .. } => taken[index as usize],
            Space::BestFit(runs) => runs.by_start.range(..=index).next_back()
                .is_none_or(|(&start, &len)| index >= start + len),
        })
    }

    pub(super) fn take(&mut self, len: u32) -> Option<u32> {
        if len == 0 || len > self.free {
            return None;
        }
        let start = match &mut self.space {
            Space::Ring { cursor, taken, too_long } => take_ring(cursor, taken, too_long, len as usize)? as u32,
            Space::BestFit(runs) => runs.take(len)?,
        };
        self.free -= len;
        Some(start)
    }

    pub(super) fn release(&mut self, start: u32, len: u32) {
        let end = start.saturating_add(len).min(self.capacity);
        if start >= end {
            return;
        }
        let returned = match &mut self.space {
            Space::Ring { taken, too_long, .. } => {
                let slots = &mut taken[start as usize..end as usize];
                let returned = slots.iter().filter(|taken| **taken).count() as u32;
                slots.fill(false);
                *too_long = usize::MAX;
                returned
            }
            Space::BestFit(runs) => runs.release(start, end),
        };
        self.free += returned;
    }
}

fn take_ring(cursor: &mut usize, taken: &mut [bool], too_long: &mut usize, len: usize) -> Option<usize> {
    if len >= *too_long {
        return None;
    }
    // A run can cross the search cursor, but never the end of the heap.
    let second_end = cursor.saturating_add(len - 1).min(taken.len());
    for range in [*cursor..taken.len(), 0..second_end] {
        let mut run = 0;
        for index in range {
            run = if taken[index] { 0 } else { run + 1 };
            if run == len {
                let end = index + 1;
                taken[end - len..end].fill(true);
                *cursor = end % taken.len();
                return Some(end - len);
            }
        }
    }
    *too_long = len;
    None
}

/// The same disjoint ranges ordered by address for coalescing and by size
/// for finding the tightest fit. Existing descriptors stay in place.
#[derive(Default)]
struct FreeRuns {
    by_start: BTreeMap<u32, u32>,
    by_size: BTreeSet<(u32, u32)>,
}

impl FreeRuns {
    fn insert(&mut self, start: u32, len: u32) {
        if len != 0 {
            self.by_start.insert(start, len);
            self.by_size.insert((len, start));
        }
    }

    fn remove(&mut self, start: u32, len: u32) {
        self.by_start.remove(&start);
        self.by_size.remove(&(len, start));
    }

    fn take(&mut self, len: u32) -> Option<u32> {
        let &(size, start) = self.by_size.range((len, 0)..).next()?;
        self.remove(start, size);
        self.insert(start + len, size - len);
        Some(start)
    }

    fn release(&mut self, mut start: u32, mut end: u32) -> u32 {
        if let Some((&left, &len)) = self.by_start.range(..=start).next_back()
            && left + len >= start
        {
            start = left;
        }
        let mut already_free = 0;
        while let Some((&next, &len)) = self.by_start.range(start..=end).next() {
            end = end.max(next + len);
            already_free += len;
            self.remove(next, len);
        }
        self.insert(start, end - start);
        end - start - already_free
    }
}

#[cfg(test)]
mod tests {
    use super::DynamicSlots;

    #[test]
    fn small_table_preserves_the_only_range_large_enough_for_the_next_table() {
        for tight in [false, true] {
            let mut slots = DynamicSlots::new(24, tight);
            let large = slots.take(12).unwrap();
            slots.take(2).unwrap();
            let small = slots.take(4).unwrap();
            slots.take(6).unwrap();
            slots.release(large, 12);
            slots.release(small, 4);

            assert_eq!(slots.take(4), Some(if tight { small } else { large }));
            assert_eq!(slots.take(12), tight.then_some(large));
        }
    }

    #[test]
    fn release_coalesces_and_counts_only_slots_that_were_taken() {
        for tight in [false, true] {
            let mut slots = DynamicSlots::new(24, tight);
            assert_eq!(slots.take(24), Some(0));
            slots.release(4, 4);
            slots.release(12, 4);
            slots.release(6, 8);
            slots.release(4, 12);
            assert_eq!(slots.free(), 12);
            assert_eq!(slots.take(12), Some(4));
            assert_eq!(slots.free(), 0);
            slots.release(23, u32::MAX);
            slots.release(u32::MAX, 20);
            assert_eq!(slots.free(), 1);
            assert_eq!(slots.taken(23), Some(false));
            assert_eq!(slots.taken(24), None);
        }
    }

    #[test]
    fn ranges_cannot_wrap_around_the_heap() {
        for tight in [false, true] {
            let mut slots = DynamicSlots::new(24, tight);
            slots.take(24).unwrap();
            slots.release(0, 4);
            slots.release(20, 4);
            assert_eq!(slots.take(5), None);
            assert_eq!(slots.take(4), Some(0));
            assert_eq!(slots.take(4), Some(20));
            assert_eq!(slots.take(1), None);
        }
    }

    #[test]
    fn loading_keeps_live_slots_when_the_peak_has_passed() {
        let mut slots = DynamicSlots::new_loading(32);
        assert!(!slots.advance_loading(|| 500));
        let first = slots.take(8).unwrap();
        let live = slots.take(14).unwrap();
        let tail = slots.take(8).unwrap();
        assert!(!slots.advance_loading(|| 501));
        slots.release(first, 8);
        slots.release(tail, 8);
        let before: Vec<_> = (0..32).map(|index| slots.taken(index)).collect();

        assert!(!slots.advance_loading(|| 620));
        assert!(slots.advance_loading(|| 621));
        assert!(!slots.advance_loading(|| 1000));
        assert_eq!(before, (0..32).map(|index| slots.taken(index)).collect::<Vec<_>>());
        assert_eq!(slots.free(), 18);
        assert_eq!(slots.take(10), Some(tail));
        slots.release(live, 14);
        assert_eq!(slots.take(14), Some(first));
    }

    #[test]
    fn another_peak_delays_the_switch() {
        let mut slots = DynamicSlots::new_loading(32);
        slots.take(30).unwrap();
        assert!(!slots.advance_loading(|| 20));
        assert!(!slots.advance_loading(|| 80));
        slots.release(20, 10);
        assert!(!slots.advance_loading(|| 199));
        assert!(slots.advance_loading(|| 200));
    }

    #[test]
    fn slot_accounting_matches_a_bitmap_through_mixed_allocations_and_releases() {
        for tight in [false, true] {
            let mut slots = DynamicSlots::new(257, tight);
            let mut taken = [false; 257];
            let mut seed = 41u32;
            for _ in 0..4096 {
                seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
                let len = ((seed >> 24) % 23 + 1) as usize;
                if seed & 7 < 5 {
                    let fits = taken.windows(len).any(|slots| slots.iter().all(|value| !value));
                    let allocated = slots.take(len as u32);
                    assert_eq!(allocated.is_some(), fits);
                    if let Some(first) = allocated {
                        let first = first as usize;
                        let range = &mut taken[first..first + len];
                        assert!(range.iter().all(|value| !value));
                        range.fill(true);
                    }
                } else {
                    let first = (seed >> 8) as usize % taken.len();
                    let end = (first + len).min(taken.len());
                    slots.release(first as u32, len as u32);
                    taken[first..end].fill(false);
                }
                assert_eq!(slots.free() as usize, taken.iter().filter(|value| !**value).count());
                for (index, &value) in taken.iter().enumerate() {
                    assert_eq!(slots.taken(index as u32), Some(value));
                }
            }
        }
    }
}
