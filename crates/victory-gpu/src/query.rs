//! Title query heaps and optional delivery of measured occlusion results.
#![allow(clippy::not_unsafe_ptr_arg_deref)]

use crate::object::{self, E_INVALIDARG, HRESULT, Iid, Object, QUERY_HEAP, Table, This, guid};
use crate::resource::PAGEABLE_IIDS;

#[cfg(all(windows, feature = "diagnostics"))]
pub(crate) mod occlusion;

#[cfg(all(windows, feature = "diagnostics"))]
pub(crate) use counts::{Event, log as log_counts, note};

#[cfg(all(windows, feature = "diagnostics"))]
mod counts {
    use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

    pub(crate) enum Event {
        Begin,
        End,
        Resolve,
        Result,
    }

    static COUNTS: [[AtomicU64; 4]; 4] =
        [const { [const { AtomicU64::new(0) }; 4] }; 4];

    pub(crate) fn note(kind: u32, event: Event, count: u64) {
        if tracing::enabled!(target: "victory_gpu::query_counts", tracing::Level::DEBUG)
            && let Some(group) = COUNTS.get(kind as usize)
        {
            group[event as usize].fetch_add(count, Relaxed);
        }
    }

    pub(crate) fn log() {
        if !tracing::enabled!(target: "victory_gpu::query_counts", tracing::Level::DEBUG) {
            return;
        }
        // Each group reports BeginQuery, EndQuery, successful ResolveQueryData,
        // and the number of resolved indices, in that order.
        let [occlusion, binary, timestamps, pipeline_statistics] =
            COUNTS.each_ref().map(|c| c.each_ref().map(|n| n.swap(0, Relaxed)));
        tracing::debug!(
            target: "victory_gpu::query_counts",
            ?occlusion,
            ?binary,
            ?timestamps,
            ?pipeline_statistics,
            "title query counts"
        );
    }
}

const HEAP_IIDS: [Iid; 4] = [
    guid(
        0x0d9658ae,
        0xed45,
        0x469e,
        [0xa6, 0x1d, 0x97, 0x0e, 0xc5, 0x83, 0xca, 0xb4],
    ),
    PAGEABLE_IIDS[0],
    PAGEABLE_IIDS[1],
    PAGEABLE_IIDS[2],
];

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub(crate) struct Desc {
    kind: u32,
    count: u32,
    nodes: u32,
}

#[repr(C)]
struct Heap {
    object: Object,
    desc: Desc,
    #[cfg(all(windows, feature = "diagnostics"))]
    mailbox: Option<std::sync::Arc<occlusion::Mailbox>>,
}

#[cfg(all(windows, feature = "diagnostics"))]
impl Drop for Heap {
    fn drop(&mut self) {
        if self.mailbox.is_some() {
            occlusion::unregister(self as *const Self as usize);
        }
    }
}

/// Device method.
pub(crate) extern "system" fn create(
    _: This,
    desc: *const Desc,
    iid: *const Iid,
    out: *mut This,
) -> HRESULT {
    // SAFETY: the title passes a description (null is tolerated).
    let Some(&desc) = (unsafe { desc.as_ref() }) else {
        return E_INVALIDARG;
    };
    tracing::debug!(?desc, "query heap");
    #[allow(unused_mut)]
    let mut heap = Box::new(Heap {
        object: Object::new(&FUNCTIONS),
        desc,
        #[cfg(all(windows, feature = "diagnostics"))]
        mailbox: None,
    });
    #[cfg(all(windows, feature = "diagnostics"))]
    if desc.kind == 0 && occlusion::forwarding() {
        heap.mailbox = Some(occlusion::register(heap.as_ref() as *const Heap as usize, desc.count));
    }
    object::hand_out(QUERY_HEAP, heap, iid, &HEAP_IIDS, out)
}

extern "system" fn query(this: This, iid: *const Iid, out: *mut This) -> HRESULT {
    object::answer(
        QUERY_HEAP,
        iid,
        object::is(iid, &HEAP_IIDS).then_some(this),
        out,
    )
}
extern "system" fn release(this: This) -> u32 {
    object::release_boxed::<Heap>(this)
}

/// IUnknown 3, object 4, device child 1.
static FUNCTIONS: Table<24> = {
    let mut f = object::d3d12_object(object::missing_table::<QUERY_HEAP, 24>());
    f[0] = query as *const ();
    f[2] = release as *const ();
    f[7] = object::parent_device as *const (); // 0x38
    Table(f)
};

#[cfg(test)]
mod tests {
    use super::*;
    use crate::object::{E_NOINTERFACE, E_POINTER, S_FALSE, S_OK, slot};

    #[test]
    fn null_descriptions_are_rejected() {
        let mut heap = std::ptr::null();
        assert_eq!(
            create(std::ptr::null(), std::ptr::null(), &HEAP_IIDS[0], &mut heap),
            E_INVALIDARG
        );
        assert!(heap.is_null());
        // The description is checked first: a probe with no room for the
        // heap fails on it rather than answering S_FALSE.
        assert_eq!(
            create(
                std::ptr::null(),
                std::ptr::null(),
                &HEAP_IIDS[0],
                std::ptr::null_mut()
            ),
            E_INVALIDARG
        );
    }

    #[test]
    fn creation_without_an_out_pointer_only_probes() {
        let desc = Desc {
            kind: 1, // timestamps
            count: 64,
            nodes: 0,
        };
        // A known interface with no out pointer asks whether creation would
        // succeed; the heap is dropped instead of handed out.
        assert_eq!(
            create(std::ptr::null(), &desc, &HEAP_IIDS[0], std::ptr::null_mut()),
            S_FALSE
        );
        // A null interface id is tolerated: no interface, no heap.
        let mut heap = std::ptr::null();
        assert_eq!(
            create(std::ptr::null(), &desc, std::ptr::null(), &mut heap),
            E_NOINTERFACE
        );
        assert!(heap.is_null());
    }

    #[test]
    fn heaps_answer_their_interfaces_and_count_references() {
        let desc = Desc {
            kind: 0, // occlusion
            count: 8,
            nodes: 0,
        };
        let null = std::ptr::null();
        let mut heap = null;
        assert_eq!(create(null, &desc, &HEAP_IIDS[0], &mut heap), S_OK);
        assert!(!heap.is_null());
        let query = slot::<extern "system" fn(This, *const Iid, *mut This) -> HRESULT>(heap, 0x0);
        // Every interface the heap answers to hands out the same object.
        for iid in &HEAP_IIDS {
            let mut out = null;
            assert_eq!(query(heap, iid, &mut out), S_OK);
            assert_eq!(out as usize, heap as usize);
        }
        // An unknown interface writes null behind and reports it missing.
        let unknown = [0u8; 16];
        let mut out = heap;
        assert_eq!(query(heap, &unknown, &mut out), E_NOINTERFACE);
        assert!(out.is_null());
        // A null interface id is tolerated rather than matched.
        let mut out = heap;
        assert_eq!(query(heap, std::ptr::null(), &mut out), E_NOINTERFACE);
        assert!(out.is_null());
        // No room for the answer is a pointer error.
        assert_eq!(query(heap, &unknown, std::ptr::null_mut()), E_POINTER);
        // References: one from creation, four from the queries, one added;
        // each release hands back what is left, the last frees the heap.
        assert_eq!(slot::<extern "system" fn(This) -> u32>(heap, 0x8)(heap), 6);
        let release = slot::<extern "system" fn(This) -> u32>(heap, 0x10);
        for left in [5, 4, 3, 2, 1, 0] {
            assert_eq!(release(heap), left);
        }
    }
}
