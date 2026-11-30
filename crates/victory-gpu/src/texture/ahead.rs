//! First uploads of textures picked by index on a copy queue of their own
//! (`VICTORY_UPLOAD_AHEAD`): read, detiled and copied by threads of ours as
//! soon as the texture pass has made them, and the slots that wait for them
//! shown when the copy has run. Recorded into the pass's list, as every other
//! upload is, the copy ran with the frame that needs it, so a slot that shows
//! its texture only after its upload ([`crate::descriptor::host::show_after`])
//! was black or grey in that frame, and in the next.
//!
//! Only a texture that no list has used is taken: made in the last second,
//! in the common state, and never asked for an upload before
//! ([`crate::resource::HostTexture::ahead`]). It stays in the common state
//! (a copy queue's copies leave it there), from which the card's shaders read
//! it as any texture.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, AtomicUsize, Ordering::{AcqRel, Acquire, Relaxed, Release}};
use std::sync::{Arc, Condvar, Mutex, OnceLock};

use windows::Win32::Graphics::Direct3D12::*;
use windows::core::Interface;

use super::Staging;
use crate::object::This;
use crate::resource::HostTexture;

/// [`HostTexture::ahead`]: no upload was asked for yet; one is on its way
/// here; it has run; one was recorded into a list.
pub(crate) const NONE: u8 = 0;
const PENDING: u8 = 1;
const DONE: u8 = 2;
pub(crate) const LISTED: u8 = 3;

/// Bytes of title memory on their way at most: past it uploads go into the
/// lists, as before.
const MOST: u64 = 96 << 20;
/// Bytes and textures of one submission at most.
const BATCH: (u64, usize) = (16 << 20, 64);

/// Whether it is on (`VICTORY_UPLOAD_AHEAD`; off).
pub(crate) fn on() -> bool {
    #[cfg(feature = "diagnostics")]
    if let Some(on) = crate::ab::pick("VICTORY_UPLOAD_AHEAD") {
        return on;
    }
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_UPLOAD_AHEAD").is_some_and(|v| v != "0"))
}

/// An upload on its way.
pub(crate) struct Job {
    staging: Arc<Staging>,
    copy: Arc<HostTexture>,
    asked: std::time::Instant,
    callbacks: Callbacks,
    taken: AtomicBool,
}

impl Job {
    /// A copy worker can start the job, or a rendering list can take it
    /// back before any worker may use the staging buffer or texture.
    fn take_owner(&self) -> bool {
        !self.taken.swap(true, AcqRel)
    }

    /// Calls `f` with whether the copy ran, immediately if already settled.
    pub(crate) fn then(&self, f: impl FnOnce(bool) + Send + 'static) {
        self.callbacks.then(f);
    }
}

type Callback = Box<dyn FnOnce(bool) + Send>;

enum UploadState {
    Waiting(Vec<Callback>),
    Finished(bool),
}

struct Callbacks(Mutex<UploadState>);

impl Callbacks {
    fn new() -> Self {
        Self(Mutex::new(UploadState::Waiting(Vec::new())))
    }

    fn then(&self, f: impl FnOnce(bool) + Send + 'static) {
        let mut state = self.0.lock().unwrap_or_else(|e| e.into_inner());
        match &mut *state {
            UploadState::Waiting(callbacks) => callbacks.push(Box::new(f)),
            UploadState::Finished(uploaded) => {
                let uploaded = *uploaded;
                drop(state);
                f(uploaded);
            }
        }
    }

    fn finish(&self, uploaded: bool) {
        let callbacks = {
            let mut state = self.0.lock().unwrap_or_else(|e| e.into_inner());
            let UploadState::Waiting(callbacks) = &mut *state else { return };
            let callbacks = std::mem::take(callbacks);
            *state = UploadState::Finished(uploaded);
            callbacks
        };
        for callback in callbacks {
            callback(uploaded);
        }
    }
}

/// What a texture asked for here gets.
pub(crate) enum Taken {
    /// A job of its own, to be [`send`] once what follows it is added.
    New(Arc<Job>),
    /// One already on its way, or that has run.
    Known(Arc<Job>),
}

static QUEUE: (Mutex<VecDeque<Arc<Job>>>, Condvar) = (Mutex::new(VecDeque::new()), Condvar::new());
/// Those on their way, by host copy ([`HostTexture::serial`]).
static ON_THEIR_WAY: Mutex<Vec<(u64, Arc<Job>)>> = Mutex::new(Vec::new());
static IN_FLIGHT: AtomicUsize = AtomicUsize::new(0);
static LANDED: Condvar = Condvar::new();
static BYTES: AtomicU64 = AtomicU64::new(0);
/// A worker failed before submission. Use the normal rendering lists for
/// remaining first uploads instead of retrying a broken copy list.
static DISABLED: AtomicBool = AtomicBool::new(false);
/// Since the start: uploads, bytes, microseconds from the asking until the
/// copy had run, the longest; askings turned down; waits of lists.
static STATS: [AtomicU64; 6] = [const { AtomicU64::new(0) }; 6];

/// Takes the first upload of `resource`'s levels from `first` on, `there` of
/// whose bytes are mapped (`u64::MAX`: not known). `None`: the list's.
pub(crate) fn take(resource: This, first: u32, there: u64) -> Option<Taken> {
    if on() { claim(resource, first, there) } else { None }
}

fn registered(way: &[(u64, Arc<Job>)], serial: u64) -> Option<Taken> {
    way.iter().find(|(id, _)| *id == serial).map(|(_, job)| Taken::Known(job.clone()))
}

fn claim(resource: This, first: u32, there: u64) -> Option<Taken> {
    if DISABLED.load(Acquire) {
        return None;
    }
    workers()?;
    let turned_down = || {
        STATS[4].fetch_add(1, Relaxed);
        None
    };
    let copy = crate::resource::host_copy(resource)?;
    match copy.ahead.load(Acquire) {
        NONE => {}
        PENDING => {
            let way = ON_THEIR_WAY.lock().unwrap_or_else(|e| e.into_inner());
            return registered(&way, copy.serial);
        }
        _ => return turned_down(),
    }
    let most = if crate::residency::limited_host_ram() { 32 << 20 } else { MOST };
    if !crate::residency::allow_staging_growth(false)
        || BYTES.load(Relaxed) >= most
        || copy.flags() & 0x7 != 0
        || copy.state.load(Relaxed) != 0
        || copy.grown.load(Relaxed)
        || copy.tiled.is_some()
        || copy.holds.lock().unwrap_or_else(|e| e.into_inner()).is_some()
        || !crate::pool::fresh(&copy.texture)
        || super::host_wrote(resource as usize)
        || crate::resource::alias_of(resource).is_some()
    {
        return turned_down();
    }
    super::PICKING.set(Some(there));
    let staging = super::staging(resource, &copy, first);
    super::PICKING.set(None);
    let Some(staging) = staging.filter(|s| {
        !s.on_demand && s.first == s.level0 && !s.uploaded.load(Relaxed) && s.once.load(Relaxed)
    }) else {
        let _ = copy.ahead.compare_exchange(NONE, LISTED, AcqRel, Acquire);
        return turned_down();
    };
    let expected = (super::no_wait() && super::fill_unlocked()).then(|| {
        if there == u64::MAX { super::mapped_bytes(staging.memory, staging.read) } else { there }
    });
    register(copy, staging, expected).or_else(turned_down)
}

fn register(copy: Arc<HostTexture>, staging: Arc<Staging>, expected: Option<u64>) -> Option<Taken> {
    let mut way = ON_THEIR_WAY.lock().unwrap_or_else(|e| e.into_inner());
    // Publish the flag while holding the same lock as a reader of the job.
    // A rendering list can take the texture while staging is being prepared.
    match copy.ahead.compare_exchange(NONE, PENDING, AcqRel, Acquire) {
        Ok(_) => {}
        Err(PENDING) => return registered(&way, copy.serial),
        Err(_) => return None,
    }
    if let Some(expected) = expected {
        staging.expected.store(expected, Relaxed);
    }
    let job = Arc::new(Job {
        staging, copy, asked: std::time::Instant::now(), callbacks: Callbacks::new(), taken: AtomicBool::new(false),
    });
    BYTES.fetch_add(job.staging.read as u64, Relaxed);
    way.push((job.copy.serial, job.clone()));
    IN_FLIGHT.store(way.len(), Release);
    Some(Taken::New(job))
}

/// Sends a job of [`take`] on its way.
pub(crate) fn send(job: &Arc<Job>) {
    if job.taken.load(Acquire) {
        return;
    }
    QUEUE.0.lock().unwrap_or_else(|e| e.into_inner()).push_back(job.clone());
    QUEUE.1.notify_one();
}

/// Waits until every upload currently on its way here has finished copying
/// and run its completion callbacks (queuing slot flips into `FLIPS`).
/// Returns how many jobs were waited for.
pub(crate) fn drain() -> usize {
    if IN_FLIGHT.load(std::sync::atomic::Ordering::Acquire) == 0 {
        return 0;
    }
    let mut way = ON_THEIR_WAY.lock().unwrap_or_else(|e| e.into_inner());
    let waiting = way.len();
    let started = std::time::Instant::now();
    while !way.is_empty() && started.elapsed().as_millis() < 2000 {
        way = LANDED
            .wait_timeout(way, std::time::Duration::from_millis(50))
            .unwrap_or_else(|e| e.into_inner())
            .0;
    }
    waiting
}

/// A rendering list needs the texture. Take over an upload that no worker
/// has started, or wait for the worker to release the texture after its fence.
pub(crate) fn listed(copy: &HostTexture) {
    if copy.ahead.compare_exchange(NONE, LISTED, AcqRel, Acquire) != Err(PENDING) {
        return;
    }
    STATS[5].fetch_add(1, Relaxed);
    let mut way = ON_THEIR_WAY.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((_, job)) = way.iter().find(|(serial, _)| *serial == copy.serial)
        && job.take_owner()
    {
        let job = job.clone();
        drop(way);
        settle(vec![job], false);
        return;
    }
    while copy.ahead.load(Acquire) == PENDING {
        way = LANDED.wait(way).unwrap_or_else(|e| e.into_inner());
    }
}

/// The copy queue and its threads, made on first use.
fn workers() -> Option<&'static ID3D12CommandQueue> {
    /// Free-threaded.
    struct Queue(ID3D12CommandQueue);
    // SAFETY: a command queue is free-threaded.
    unsafe impl Send for Queue {}
    // SAFETY: as above.
    unsafe impl Sync for Queue {}
    static WORKERS: OnceLock<Option<Queue>> = OnceLock::new();
    WORKERS
        .get_or_init(|| {
            let host = crate::host::host()?;
            // SAFETY: plain object creation.
            let queue: ID3D12CommandQueue = unsafe {
                host.device
                    .CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC {
                        Type: D3D12_COMMAND_LIST_TYPE_COPY,
                        ..Default::default()
                    })
                    .ok()?
            };
            for n in 0..2 {
                let worker = Worker::new(&host.device, queue.clone()).ok()?;
                std::thread::Builder::new().name(format!("uploads ahead {n}")).spawn(move || worker.work()).ok()?;
            }
            Some(Queue(queue))
        })
        .as_ref()
        .map(|q| &q.0)
}

struct Worker {
    queue: ID3D12CommandQueue,
    allocator: ID3D12CommandAllocator,
    list: ID3D12GraphicsCommandList,
    fence: ID3D12Fence,
}

// SAFETY: a worker's objects are its thread's own; the queue is free-threaded.
unsafe impl Send for Worker {}

impl Worker {
    fn new(device: &ID3D12Device, queue: ID3D12CommandQueue) -> windows::core::Result<Worker> {
        // SAFETY: plain object creation.
        unsafe {
            let allocator: ID3D12CommandAllocator = device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_COPY)?;
            let list: ID3D12GraphicsCommandList =
                device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_COPY, &allocator, None)?;
            list.Close()?;
            Ok(Worker { queue, allocator, list, fence: device.CreateFence(0, D3D12_FENCE_FLAG_NONE)? })
        }
    }

    fn work(self) {
        let mut value = 0;
        loop {
            let mut jobs = Vec::new();
            {
                let mut queue = QUEUE.0.lock().unwrap_or_else(|e| e.into_inner());
                while queue.is_empty() {
                    queue = QUEUE.1.wait(queue).unwrap_or_else(|e| e.into_inner());
                }
                let mut bytes = 0;
                while bytes < BATCH.0 && jobs.len() < BATCH.1
                    && let Some(job) = queue.pop_front()
                {
                    bytes += job.staging.read as u64;
                    jobs.push(job);
                }
            }
            jobs.retain(|job| job.take_owner());
            if jobs.is_empty() {
                continue;
            }
            value += 1;
            let uploaded = !DISABLED.load(Acquire) && match self.copy(&jobs, value) {
                Ok(()) => true,
                Err(error) => {
                    DISABLED.store(true, Release);
                    tracing::warn!(%error, "texture upload stopped before submission; retrying in rendering lists");
                    false
                }
            };
            finish(jobs, uploaded);
        }
    }

    fn copy(&self, jobs: &[Arc<Job>], value: u64) -> windows::core::Result<()> {
        for job in jobs {
            job.staging.refresh();
        }
        // SAFETY: this worker's allocator and list, whose last submission has
        // run; the jobs hold what the list names until after the wait.
        unsafe {
            self.allocator.Reset()?;
            self.list.Reset(&self.allocator, None)?;
            for job in jobs {
                job.record(&self.list);
            }
            self.list.Close()?;
            self.queue.ExecuteCommandLists(&[Some(self.list.cast()?)]);
            // Submitted: we cannot recycle the jobs' resources or retry
            // on another queue without proving this queue has finished.
            if let Err(error) = self.queue.Signal(&self.fence, value) {
                crate::host::fail(format_args!("could not signal the texture upload queue: {error}"));
            }
            let waited = self.fence.SetEventOnCompletion(value, windows::Win32::Foundation::HANDLE::default());
            let completed = self.fence.GetCompletedValue();
            if completed == u64::MAX || completed < value {
                crate::host::fail(format_args!("texture upload fence did not complete ({completed}, expected {value}): {waited:?}"));
            }
        }
        Ok(())
    }
}

impl Job {
    /// # Safety
    /// `list` is an open copy list, and the job lives until it has run.
    unsafe fn record(&self, list: &ID3D12GraphicsCommandList) {
        let (s, texture) = (&self.staging, &self.copy.texture);
        for (i, footprint) in s.footprints.iter().enumerate() {
            let to = D3D12_TEXTURE_COPY_LOCATION {
                // SAFETY: a borrowed pointer the location never releases.
                pResource: unsafe { std::mem::transmute_copy(texture) },
                Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: s.first - s.level0 + i as u32 },
            };
            let from = D3D12_TEXTURE_COPY_LOCATION {
                // SAFETY: as above.
                pResource: unsafe { std::mem::transmute_copy(&s.buffer) },
                Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                    PlacedFootprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT { Offset: s.base + footprint.Offset, ..*footprint },
                },
            };
            // SAFETY: the caller's.
            unsafe { list.CopyTextureRegion(&to, 0, 0, 0, &from, None) };
        }
    }
}

/// The jobs finished or were rejected before submission.
fn finish(jobs: Vec<Arc<Job>>, uploaded: bool) {
    settle(jobs, uploaded);
    crate::descriptor::host::flip_now();
}

fn settle(jobs: Vec<Arc<Job>>, uploaded: bool) {
    for job in &jobs {
        if uploaded {
            job.staging.uploaded.store(true, Relaxed);
            job.staging.dirty.store(false, Relaxed);
            job.staging.note_held(true);
        }
        job.copy.ahead.store(if uploaded { DONE } else { LISTED }, Release);
        BYTES.fetch_sub(job.staging.read as u64, Relaxed);
    }
    // Rendering lists can touch the resource once the worker releases it.
    // They may hold locks needed by callbacks, so wake them before callbacks.
    {
        let _way = ON_THEIR_WAY.lock().unwrap_or_else(|e| e.into_inner());
        LANDED.notify_all();
    }
    for job in jobs.iter().filter(|_| uploaded) {
        let us = job.asked.elapsed().as_micros() as u64;
        let n = STATS[0].fetch_add(1, Relaxed) + 1;
        let bytes = STATS[1].fetch_add(job.staging.read as u64, Relaxed) + job.staging.read as u64;
        let all = STATS[2].fetch_add(us, Relaxed) + us;
        let most = STATS[3].fetch_max(us, Relaxed).max(us);
        if n == 1 || n.is_multiple_of(5000) {
            tracing::info!(
                "textures uploaded ahead of the lists (VICTORY_UPLOAD_AHEAD=1), since the start: {n}, {} MB, {:.1} ms from the asking until they were there, the longest {:.0}; {} turned down, {} waited for by lists",
                bytes >> 20,
                all as f64 / n as f64 / 1e3,
                most as f64 / 1e3,
                STATS[4].load(Relaxed),
                STATS[5].load(Relaxed)
            );
        }
    }
    for job in &jobs {
        job.callbacks.finish(uploaded);
    }
    // Remove from `ON_THEIR_WAY` only after `job.then` callbacks have queued
    // their `FLIPS` entries so `drain()` observes every flip ready to apply.
    {
        let mut way = ON_THEIR_WAY.lock().unwrap_or_else(|e| e.into_inner());
        way.retain(|(serial, _)| !jobs.iter().any(|job| job.copy.serial == *serial));
        IN_FLIGHT.store(way.len(), std::sync::atomic::Ordering::Release);
        LANDED.notify_all();
    }
}

#[cfg(test)]
pub(crate) fn fail_before_submission(job: Arc<Job>) {
    finish(vec![job], false);
}

/// Whether `resource`'s host copy was filled here: no list still brings what
/// it shows.
pub(crate) fn there(resource: This) -> bool {
    crate::resource::made_copy(resource).is_some_and(|copy| copy.ahead.load(Acquire) == DONE)
}

/// The state of [`HostTexture::ahead`] of a new host copy.
pub(crate) fn fresh() -> AtomicU8 {
    AtomicU8::new(NONE)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_texture() -> This {
        use windows_sys::Win32::System::Memory::{MEM_COMMIT, MEM_RESERVE, PAGE_READWRITE, VirtualAlloc};
        let desc = [3u32, 0, 0, 0, 128, 0, 128, 0x8_0001, 98, 1, 0, 0x105, 0, 0];
        let len = crate::resource::placed_bytes(&desc).unwrap() as usize;
        // SAFETY: private test memory stays mapped until process exit.
        let at = unsafe { VirtualAlloc(std::ptr::null(), len, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE) }.cast::<u8>();
        assert!(!at.is_null());
        // SAFETY: the requested allocation is writable.
        unsafe { at.write_bytes(0x71, len) };
        let texture = crate::resource::texture_at(at as u64, &desc).unwrap();
        crate::resource::want_level(texture, 0);
        texture
    }

    #[test]
    fn foreground_upload_takes_over_before_a_worker_starts() {
        let host = crate::host::host().expect("a D3D12 device for texture uploads");
        let texture = test_texture();
        let copy = crate::resource::host_copy(texture).unwrap();
        let Some(Taken::New(job)) = claim(texture, 0, u64::MAX) else { panic!("background upload was not claimed") };
        let list = host.new_list().unwrap();
        let (notice, outcome) = std::sync::mpsc::channel();
        job.then(move |copied| notice.send(copied).unwrap());
        // The background job is registered, but not yet sent to a worker.
        super::super::UPLOAD_STAGED.set(false);
        super::super::upload_from(&list, texture, 0);
        assert_eq!(copy.ahead.load(Acquire), LISTED);
        assert!(super::super::UPLOAD_STAGED.get());
        assert!(super::super::upload_listed(&list, texture, 0));
        assert_eq!(outcome.try_recv(), Ok(false));
        assert!(!job.take_owner(), "a worker cannot start a reclaimed job");
        assert!(register(copy, job.staging.clone(), None).is_none(), "late preparation cannot regain ownership");
        list.close();
        host.execute(&[&list]);
        assert_eq!(host.log_messages(), None);
    }

    #[test]
    fn rendering_waits_for_active_copy_without_waiting_for_its_callbacks() {
        use std::{sync::mpsc, time::Duration};
        let texture = test_texture();
        let copy = crate::resource::host_copy(texture).unwrap();
        let Some(Taken::New(job)) = claim(texture, 0, u64::MAX) else { panic!("background upload was not claimed") };
        assert!(job.take_owner());
        let (finished, complete) = mpsc::channel();
        let (allow_callback, release_callback) = mpsc::channel();
        job.then(move |_| { let _ = release_callback.recv(); });
        std::thread::scope(|scope| {
            let (entered, started) = mpsc::channel();
            let copy = &copy;
            scope.spawn(move || {
                entered.send(()).unwrap();
                listed(copy);
                finished.send(()).unwrap();
            });
            started.recv().unwrap();
            let done_too_early = complete.recv_timeout(Duration::from_millis(40)).is_ok();
            scope.spawn(move || settle(vec![job], false));
            let done_without_callback = complete.recv_timeout(Duration::from_secs(2)).is_ok();
            allow_callback.send(()).unwrap();
            assert!(!done_too_early, "a running worker still owns the resource");
            assert!(done_without_callback, "the worker's callback can depend on the recording thread");
        });
    }

    #[test]
    fn a_failed_upload_reports_failure_to_callbacks_added_before_and_after() {
        let callbacks = Callbacks::new();
        let (send, receive) = std::sync::mpsc::channel();
        let before = send.clone();
        callbacks.then(move |uploaded| before.send((1, uploaded)).unwrap());
        assert!(receive.try_recv().is_err());
        callbacks.finish(false);
        callbacks.then(move |uploaded| send.send((2, uploaded)).unwrap());
        assert_eq!(receive.try_iter().collect::<Vec<_>>(), [(1, false), (2, false)]);
    }

    /// The texels of a placed texture arrive by the copy queue, all levels of
    /// them, and what waits for them is called then; a second asking finds the
    /// first on its way, and a later one is the list's.
    #[test]
    fn a_placed_texture_is_filled_ahead_of_the_lists() {
        use windows_sys::Win32::System::Memory::{MEM_COMMIT, MEM_RESERVE, PAGE_READWRITE, VirtualAlloc};
        let Some(host) = crate::host::host() else { return };
        // 256x256 BC7, nine levels.
        let desc = [3u32, 0, 0, 0, 256, 0, 256, 0x9_0001, 98, 1, 0, 0x105, 0, 0];
        let whole = crate::resource::placed_bytes(&desc).unwrap() as usize;
        // SAFETY: memory of our own that stays.
        let at = unsafe { VirtualAlloc(std::ptr::null(), whole, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE) }.cast::<u8>();
        // SAFETY: as above.
        unsafe { (0..whole).for_each(|i| at.add(i).write((i * 13 + i / 509) as u8)) };
        let texture = crate::resource::texture_at(at as u64, &desc).unwrap();
        crate::resource::want_level(texture, 0);
        let copy = crate::resource::host_copy(texture).unwrap();
        if !crate::pool::fresh(&copy.texture) {
            return;
        }
        assert!(!there(texture));
        let Some(Taken::New(job)) = claim(texture, 0, u64::MAX) else { panic!("not taken") };
        let (told, heard) = std::sync::mpsc::channel();
        let also = told.clone();
        let Some(Taken::Known(same)) = claim(texture, 0, u64::MAX) else { panic!("not known") };
        assert!(Arc::ptr_eq(&job, &same));
        job.then(move |uploaded| if uploaded { told.send(1).unwrap() });
        same.then(move |uploaded| if uploaded { also.send(2).unwrap() });
        send(&job);
        let wait = std::time::Duration::from_secs(20);
        assert_eq!((heard.recv_timeout(wait), heard.recv_timeout(wait)), (Ok(1), Ok(2)));
        assert!(there(texture) && claim(texture, 0, u64::MAX).is_none());
        // Level 0 as the card has it, and as the layout says.
        let layout = crate::resource::texture_memory(texture)
            .and_then(|(_, d)| crate::resource::texture_layout(&d).map(|t| t.planes[0].layout.clone()))
            .unwrap();
        let (pitch, rows) = (1024usize, 64usize);
        let mut expected = vec![0u8; pitch * rows];
        // SAFETY: the memory above.
        let tiled = unsafe { std::slice::from_raw_parts(at, whole) };
        layout.detile(tiled, 0, 0, &mut expected, pitch, pitch * rows).unwrap();
        let back = host.read_back_buffer((pitch * rows) as u64).unwrap();
        let list = host.new_list().unwrap();
        list.close();
        list.reset();
        let footprint = D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
            Offset: 0,
            Footprint: D3D12_SUBRESOURCE_FOOTPRINT {
                Format: windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT(98),
                Width: 256,
                Height: 256,
                Depth: 1,
                RowPitch: pitch as u32,
            },
        };
        let to = D3D12_TEXTURE_COPY_LOCATION {
            // SAFETY: a borrowed pointer the location never releases.
            pResource: unsafe { std::mem::transmute_copy(&back) },
            Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { PlacedFootprint: footprint },
        };
        let from = D3D12_TEXTURE_COPY_LOCATION {
            // SAFETY: as above.
            pResource: unsafe { std::mem::transmute_copy(&copy.texture) },
            Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: 0 },
        };
        // SAFETY: an open list, live resources; the mapping spans the buffer.
        unsafe {
            list.list.CopyTextureRegion(&to, 0, 0, 0, &from, None);
            list.close();
            host.execute(&[&list]);
            let mut data = std::ptr::null_mut();
            back.Map(0, None, Some(&mut data)).unwrap();
            let seen = std::slice::from_raw_parts(data.cast::<u8>(), pitch * rows);
            assert!(seen == expected.as_slice(), "level 0's blocks");
            back.Unmap(0, None);
        }
    }

    #[test]
    fn drain_waits_until_then_callbacks_have_run() {
        use std::sync::atomic::AtomicBool;
        use windows_sys::Win32::System::Memory::{MEM_COMMIT, MEM_RESERVE, PAGE_READWRITE, VirtualAlloc};
        let Some(_host) = crate::host::host() else { return };
        let desc = [3u32, 0, 0, 0, 128, 0, 128, 0x8_0001, 98, 1, 0, 0x105, 0, 0];
        let whole = crate::resource::placed_bytes(&desc).unwrap() as usize;
        // SAFETY: memory of our own that stays for the test.
        let at = unsafe { VirtualAlloc(std::ptr::null(), whole, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE) }.cast::<u8>();
        // SAFETY: as above.
        unsafe { std::ptr::write_bytes(at, 0x5a, whole) };
        let texture = crate::resource::texture_at(at as u64, &desc).unwrap();
        crate::resource::want_level(texture, 0);
        let copy = crate::resource::host_copy(texture).unwrap();
        if !crate::pool::fresh(&copy.texture) {
            return;
        }
        let Some(Taken::New(job)) = claim(texture, 0, u64::MAX) else { panic!("not taken") };
        let ran = Arc::new(AtomicBool::new(false));
        let flag = ran.clone();
        job.then(move |uploaded| flag.store(uploaded, std::sync::atomic::Ordering::Release));
        send(&job);
        assert!(drain() >= 1);
        assert!(ran.load(std::sync::atomic::Ordering::Acquire), "job.then callback must run before drain() returns");
        assert_eq!(drain(), 0);
    }
}
