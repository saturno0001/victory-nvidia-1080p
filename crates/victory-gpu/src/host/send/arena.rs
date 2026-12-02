use std::ops::Range;
use std::sync::{Arc, Mutex};

const ALIGNMENT: u64 = 256;

pub(super) struct FreeRanges(Vec<Range<u64>>);

impl FreeRanges {
    pub(super) fn new(size: u64) -> Self {
        Self(vec![0..size])
    }

    fn take(&mut self, size: u64) -> Option<Range<u64>> {
        let size = size.checked_next_multiple_of(ALIGNMENT)?;
        if size == 0 {
            return None;
        }
        let (index, _) = self.0.iter().enumerate()
            .filter(|(_, range)| range.end - range.start >= size)
            .min_by_key(|(_, range)| range.end - range.start)?;
        let free = &mut self.0[index];
        let taken = free.start..free.start + size;
        free.start = taken.end;
        if free.is_empty() {
            self.0.remove(index);
        }
        Some(taken)
    }

    fn release(&mut self, mut range: Range<u64>) {
        let mut position = self.0.partition_point(|free| free.start < range.start);
        if position > 0 && self.0[position - 1].end == range.start {
            position -= 1;
            range.start = self.0.remove(position).start;
        }
        if self.0.get(position).is_some_and(|free| free.start == range.end) {
            range.end = self.0.remove(position).end;
        }
        self.0.insert(position, range);
    }
}

pub(super) struct Lease {
    pool: Arc<Mutex<FreeRanges>>,
    range: Range<u64>,
}

impl Lease {
    pub(super) fn take(pool: &Arc<Mutex<FreeRanges>>, size: u64) -> Option<Self> {
        let range = pool.lock().unwrap_or_else(|e| e.into_inner()).take(size)?;
        Some(Self { pool: pool.clone(), range })
    }

    pub(super) fn offset(&self) -> u64 {
        self.range.start
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        self.pool.lock().unwrap_or_else(|e| e.into_inner()).release(self.range.clone());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn upload_leases_protect_in_flight_ranges_and_merge_on_return() {
        let pool = Arc::new(Mutex::new(FreeRanges::new(2048)));
        let a = Lease::take(&pool, 257).unwrap();
        let b = Lease::take(&pool, 513).unwrap();
        let c = Lease::take(&pool, 768).unwrap();
        assert_eq!((a.offset(), b.offset(), c.offset()), (0, 512, 1280));
        assert!(Lease::take(&pool, 1).is_none());
        drop(c);
        drop(a);
        assert!(Lease::take(&pool, 769).is_none());
        let d = Lease::take(&pool, 500).unwrap();
        assert_eq!(d.offset(), 0);
        drop(b);
        drop(d);
        assert_eq!(Lease::take(&pool, 2048).unwrap().offset(), 0);
        assert!(Lease::take(&pool, 0).is_none());
        assert!(Lease::take(&pool, u64::MAX).is_none());
    }
}
