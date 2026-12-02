//! A bounded sample of the title's arguments before the thin recorder drops them.

use std::cell::Cell;
use std::sync::OnceLock;
use std::time::Instant;

struct Window {
    start: Instant,
    from: u64,
    until: u64,
}

fn read<const N: usize>(ptr: *const u8) -> Option<[u32; N]> {
    let mut words = [0u32; N];
    // SAFETY: the destination belongs to us and the source is title memory.
    // The configured window activates only after the safe copy handler is installed.
    unsafe { crate::safecopy::copy(words.as_mut_ptr().cast(), ptr, size_of_val(&words)) }.then_some(words)
}

pub(super) fn record(group_count: u32, groups: *const u8) {
    static WINDOW: OnceLock<Option<Window>> = OnceLock::new();
    let Some(window) = WINDOW.get_or_init(|| {
        let value = std::env::var("VICTORY_BARRIER_GROUP_SAMPLE").ok()?;
        let (from, until) = value.split_once('+')?;
        let (from, until) = (from.parse().ok()?, until.parse().ok()?);
        (from < until && crate::safecopy::on()).then(|| Window { start: Instant::now(), from, until })
    }) else { return };
    thread_local! { static NEXT: Cell<u32> = const { Cell::new(0) }; }
    let take = NEXT.with(|next| {
        let count = next.get();
        next.set((count + 1) % 127);
        count == 0
    });
    if !take || group_count == 0 || groups.is_null() {
        return;
    }
    let elapsed = window.start.elapsed().as_secs();
    if !(window.from..window.until).contains(&elapsed) {
        return;
    }
    // Test the Windows layout (type, count, pointer) without interpreting unverified enums or dereferencing pointers.
    for index in 0..group_count.min(8) {
        let Some([kind, count, lo, hi]) = read::<4>(groups.wrapping_add(index as usize * 16)) else {
            tracing::info!(elapsed, group_count, index, "barrier sample unreadable header");
            break;
        };
        let address = (u64::from(hi) << 32 | u64::from(lo)) as usize;
        let payload = if kind <= 2 && (1..=1024).contains(&count) && address >= 0x10000 && address & 3 == 0 {
            read::<4>(address as *const u8)
        } else {
            None
        };
        tracing::info!(elapsed, group_count, index, kind, count, ?payload, "barrier sample");
    }
}
