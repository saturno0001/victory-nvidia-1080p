//! Diagnostics: which host copies' bytes cross the bus, and which way: per
//! copy (title address, bytes) what was sent up and what shaders wrote that
//! was fetched, a frame; and how many different 64 KiB pieces of it. Every
//! five seconds, the eight that move most. For placing resources: a copy whose
//! pieces are fetched every frame and never sent up is written by shaders
//! alone, and nobody but shaders may read it.

use std::collections::{HashMap, HashSet};
use std::sync::Mutex;

/// Of a copy, each way (up, fetched): bytes, and the pieces (64 KiB).
#[derive(Default)]
struct Moved {
    bytes: [u64; 2],
    pieces: [HashSet<u32>; 2],
}

pub(super) const UP: usize = 0;
pub(super) const FETCHED: usize = 1;

static MOVED: Mutex<Option<HashMap<(u64, u64), Moved>>> = Mutex::new(None);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quiet_diagnostics_do_not_scan_transfer_ranges() {
        let visited = std::cell::Cell::new(false);
        tracing::subscriber::with_default(tracing::subscriber::NoSubscriber::default(), || {
            moved(UP, std::iter::once_with(|| {
                visited.set(true);
                ((u64::MAX, 64), std::iter::once((0, 64)))
            }));
        });
        assert!(!visited.get());
    }
}

/// Ranges of each copy (title address and size) that went `way` together.
pub(super) fn moved<R>(way: usize, copies: impl Iterator<Item = ((u64, u64), R)>)
where
    R: Iterator<Item = (usize, usize)>,
{
    if !tracing::enabled!(tracing::Level::INFO) {
        return;
    }
    let mut all = MOVED.lock().unwrap_or_else(|e| e.into_inner());
    let all = all.get_or_insert_with(Default::default);
    for (span, ranges) in copies {
        let m = all.entry(span).or_default();
        // (Thousands of runs lie in one piece, one after the other.)
        let mut last = u32::MAX;
        for (from, to) in ranges.filter(|r| r.0 < r.1) {
            m.bytes[way] += (to - from) as u64;
            let (first, end) = ((from >> 16) as u32, ((to - 1) >> 16) as u32);
            if (first, end) != (last, last) {
                m.pieces[way].extend(first..=end);
            }
            last = end;
        }
    }
}

/// For the log, over `frames` frames.
pub(super) fn line(frames: f64) {
    let all = MOVED.lock().unwrap_or_else(|e| e.into_inner()).take().unwrap_or_default();
    let mut all: Vec<_> = all.into_iter().collect();
    all.sort_by_key(|(_, m)| std::cmp::Reverse(m.bytes[0] + m.bytes[1]));
    let mb = |b: u64| b as f64 / 1e6 / frames.max(1.0);
    let sum = |way: usize| all.iter().map(|(_, m)| m.bytes[way]).sum::<u64>();
    // Copies that only move one way.
    let only = |way: usize| all.iter().filter(|(_, m)| m.bytes[1 - way] == 0).map(|(_, m)| m.bytes[way]).sum::<u64>();
    tracing::info!(
        "landings in title memory looked at by refreshes per frame (VICTORY_LAND_ECHO=0: sent up): {:.1} MB held already and left, \
         {:.1} MB the title's too",
        mb(crate::shadow::ECHO[0].swap(0, std::sync::atomic::Ordering::Relaxed)),
        mb(crate::shadow::ECHO[1].swap(0, std::sync::atomic::Ordering::Relaxed)),
    );
    tracing::info!(
        "bytes of host copies over the bus per frame: {:.1} MB up ({:.1} of copies nothing was fetched from), {:.1} MB fetched \
         ({:.1} of copies nothing was sent up to), {} copies; the most:",
        mb(sum(UP)),
        mb(only(UP)),
        mb(sum(FETCHED)),
        mb(only(FETCHED)),
        all.len()
    );
    for ((start, len), m) in all.into_iter().take(8) {
        let both = m.pieces[0].intersection(&m.pieces[1]).count();
        tracing::info!(
            "  {start:#x}+{len:#x}: {:.2} MB up in {} different pieces, {:.2} MB fetched in {}, {both} of them both ways",
            mb(m.bytes[0]),
            m.pieces[0].len(),
            mb(m.bytes[1]),
            m.pieces[1].len()
        );
    }
}
