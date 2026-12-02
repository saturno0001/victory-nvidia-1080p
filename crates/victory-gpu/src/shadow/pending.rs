use std::ops::{Deref, DerefMut};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, MutexGuard};

#[derive(Default)]
pub(super) struct PendingWrites {
    ranges: Mutex<Vec<(usize, usize)>>,
    /// False only when the list is empty and no editor is changing it.
    may_have_writes: AtomicBool,
}

impl PendingWrites {
    fn lock(&self) -> MutexGuard<'_, Vec<(usize, usize)>> {
        self.ranges.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(super) fn read<R>(&self, read: impl FnOnce(&[(usize, usize)]) -> R) -> R {
        read(&self.lock())
    }

    pub(super) fn edit(&self) -> PendingWriteEdit<'_> {
        let ranges = self.lock();
        if ranges.is_empty() {
            self.may_have_writes.store(true, Ordering::Release);
        }
        PendingWriteEdit { ranges, may_have_writes: &self.may_have_writes }
    }

    pub(super) fn is_empty(&self) -> bool {
        !self.may_have_writes.load(Ordering::Acquire) || self.read(<[_]>::is_empty)
    }

    pub(super) fn overlaps(&self, from: usize, to: usize) -> bool {
        self.may_have_writes.load(Ordering::Acquire)
            && self.read(|ranges| ranges.iter().any(|&(a, e)| a < to && e > from))
    }
}

pub(super) struct PendingWriteEdit<'a> {
    ranges: MutexGuard<'a, Vec<(usize, usize)>>,
    may_have_writes: &'a AtomicBool,
}

impl Deref for PendingWriteEdit<'_> {
    type Target = Vec<(usize, usize)>;

    fn deref(&self) -> &Self::Target {
        &self.ranges
    }
}

impl DerefMut for PendingWriteEdit<'_> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.ranges
    }
}

impl Drop for PendingWriteEdit<'_> {
    fn drop(&mut self) {
        // Publish before unlocking, while the count still belongs to this editor.
        if self.ranges.is_empty() {
            self.may_have_writes.store(false, Ordering::Release);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::PendingWrites;

    #[test]
    fn empty_checks_do_not_wait_for_the_ranges_lock() {
        use std::sync::mpsc;
        use std::time::Duration;

        let writes = PendingWrites::default();
        let ranges = writes.lock();
        std::thread::scope(|scope| {
            let (ready, ready_rx) = mpsc::channel();
            let (done, done_rx) = mpsc::channel();
            let pending = &writes;
            scope.spawn(move || {
                ready.send(()).unwrap();
                let _ = done.send((pending.is_empty(), pending.overlaps(4, 8)));
            });
            ready_rx.recv().unwrap();
            let result = done_rx.recv_timeout(Duration::from_secs(1));
            drop(ranges);
            assert_eq!(result, Ok((true, false)));
        });
    }

    #[test]
    fn additions_and_partial_retirements_preserve_active_ranges() {
        let writes = PendingWrites::default();
        writes.edit().extend([(4, 10), (12, 16)]);
        assert!(!writes.is_empty());
        assert!(writes.overlaps(3, 5));
        assert!(!writes.overlaps(10, 12));

        writes.edit().retain(|&range| range != (4, 10));
        assert!(!writes.overlaps(4, 10));
        assert!(writes.overlaps(14, 17));
        assert!(!writes.is_empty());

        writes.edit().clear();
        assert!(writes.is_empty());
        assert!(!writes.overlaps(4, 20));
    }
}
