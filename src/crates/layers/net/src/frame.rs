//! Network frames, and the pool they are recycled through.
//!
//! Without the pool every frame costs three things that have nothing to do
//! with networking: an allocation, a virtual-to-physical walk (which
//! temporarily maps a page per level and invalidates the TLB for each), and
//! on release a free whose page allocator shoots down the TLB on every other
//! CPU and waits for all of them to answer. The last is not merely slow --
//! it is what deadlocked this kernel when a driver freed a frame under its
//! transmit lock. A datapath that never calls the allocator cannot have that
//! bug.
//!
//! So frames are built once at boot: a fixed size, a physical address
//! resolved then and never again. A per-CPU cache serves the common case
//! with interrupts off and no atomics, so a frame released on a CPU is handed
//! back out on the same CPU while it is still in that core's cache. Behind
//! the caches is one lockless ring, touched only in batches when a cache runs
//! dry or fills.

pub(crate) mod recycle;

use core::alloc::Layout;
use core::cell::Cell;
use core::ptr::NonNull;
use core::sync::atomic::{AtomicBool, AtomicIsize, AtomicU8, AtomicU32, AtomicUsize, Ordering};

use kcore::once::Once;
use kcore::percpu::{ConstInit, CpuLocal, LocalCounter, PerCpu};
use kcore::ring::LocklessRing;
use kcore::klog;

/// Data bytes per frame. Two kilobytes covers a 1500-byte MTU with room for
/// the headers a driver prepends, and keeps the whole frame inside one page.
pub const FRAME_CAPACITY: usize = 2048;

/// Headroom, not a measured need. On virtio at fourteen thousand packets a
/// second the pool never once ran dry -- two frames in flight out of a
/// thousand, because transmits complete as fast as they are posted and the
/// frame comes straight back. What that does not say is how many a different
/// driver holds, and the cost of being wrong upward is 8 MiB on a machine
/// with sixty-four gigabytes, while the cost of being wrong downward is drops
/// on a datapath. `netframes=N` overrides it, which is the part that helps:
/// the number can be raised on the machine in question and checked against
/// `netpool` without a rebuild.
pub const DEFAULT_FRAME_COUNT: usize = 4096;

/// How many frames a cache holds, and how many move between a cache and the
/// ring at once. The batching is the whole point: the ring is touched once
/// per batch instead of once per packet.
const CACHE_SIZE: usize = 64;
const BATCH: usize = 32;

/* ---- a frame ---- */

/// The frame itself: a few words, and its buffer straight after them in the
/// same allocation. Nothing outside this file sees one -- the layer holds a
/// `Frame`, a driver holds a handle and reaches the bytes through
/// `kcore::net` -- so every way to one is below.
struct RawFrame {
    /// Where the queue this frame is on goes next. The queue's alone: a
    /// frame is on one queue at a time, and only what holds that queue looks
    /// here.
    next: Cell<*mut RawFrame>,
    data: NonNull<u8>,
    data_phys: usize,
    /// Bytes it has room for, which is what its release frees
    capacity: usize,
    /// Bytes in the frame now
    len: AtomicUsize,
    /// What its holder outside the image may write and send of the buffer:
    /// all of it, but for a frame a module asked for to send, the length it
    /// asked for -- zeroed (`kernel_netframe_alloc_tx`). The pool hands
    /// frames out as their last user left them.
    room: AtomicUsize,
    /// When this reaches zero the frame goes back where it came from
    refcount: AtomicIsize,
    /// Back to the pool, that is, rather than to the allocator
    pooled: bool,
    // Zero for the main ring, or one plus a node index. A frame
    // released on a different node must return to its original ring.
    home: u8,
    // Sideband only. The queue hand-off publishes this with the bytes.
    tcp_checksum: AtomicU8,
    // Occupies existing padding. Valid only under RX_TIMED, so every
    // mutation that resets the checksum also invalidates the timestamp.
    rx_time: AtomicU32,
    // TCP and the SQ may both retain this payload. Once sealed, the
    // bytes and length stay immutable until the last reference drops.
    tx_sealed: AtomicBool,
}

const SOFTWARE: u8 = 0;
const RX_VERIFIED: u8 = 1;
const RX_TIMED: u8 = 2;
const TX_REQUEST: u8 = 3;
// Only locally generated first transmissions may be coalesced.
const TX_SEGMENT: u8 = 4;
// For n >= 2 the queue holds a complete first packet followed by n-1
// payload buffers. Only a driver advertising tcp_bulk receives this form.
const TX_BULK: u8 = 5;
pub(crate) const MAX_BULK: usize = 8;
fn group_len(tag: u8) -> usize {
    if tag < TX_BULK { 1 } else { usize::from(tag - TX_BULK) + 2 }
}

impl RawFrame {
    fn layout(capacity: usize) -> Option<Layout> {
        let size = core::mem::size_of::<RawFrame>().checked_add(capacity)?;
        Layout::from_size_align(size, core::mem::align_of::<RawFrame>()).ok()
    }

    /// One frame from the allocator, its physical address resolved here and
    /// never again.
    fn build(capacity: usize, pooled: bool, home: u8) -> Option<IdleFrame> {
        let layout = Self::layout(capacity)?;

        /* Never zero-sized: the header alone is not. */
        let raw = unsafe { alloc::alloc::alloc_zeroed(layout) };
        let frame = NonNull::new(raw as *mut RawFrame)?;
        /* One allocation: the buffer starts where the header ends. */
        let data = unsafe { NonNull::new_unchecked(raw.add(core::mem::size_of::<RawFrame>())) };

        let data_phys = kcore::dma::virt_to_phys(data.as_ptr()) as usize;
        if data_phys == 0 {
            unsafe { alloc::alloc::dealloc(raw, layout) };
            return None;
        }
        /* A device is pointed at `data_phys` and the frame's length, so the
         * buffer is one run of physical memory or it is no frame: a heap
         * block of a page and more is pages taken one by one, and a device
         * given one past its first page read -- or wrote -- RAM that was
         * another owner's. `alloc_tx` holds a frame to FRAME_CAPACITY, which
         * with its header is a block of one page at most -- a pool's block,
         * which no page boundary cuts, or a page of its own -- so this
         * holds; were the heap to change, a frame would stop here rather
         * than reach a device. */
        let last = kcore::dma::virt_to_phys(data.as_ptr().wrapping_add(capacity.max(1) - 1)) as usize;
        assert!(last == data_phys + (capacity.max(1) - 1),
            "net: a frame of {} bytes whose buffer is not one run of physical memory ({:#x}, then {:#x})",
            capacity, data_phys, last);

        /* Fresh memory of the header's size and alignment. */
        unsafe {
            frame.as_ptr().write(RawFrame {
                next: Cell::new(core::ptr::null_mut()),
                data,
                data_phys,
                capacity,
                len: AtomicUsize::new(0),
                room: AtomicUsize::new(capacity),
                refcount: AtomicIsize::new(0),
                pooled, home,
                tcp_checksum: AtomicU8::new(SOFTWARE),
                rx_time: AtomicU32::new(0),
                tx_sealed: AtomicBool::new(false),
            });
        }
        Some(IdleFrame(frame))
    }

    fn len(&self) -> usize {
        self.len.load(Ordering::Relaxed)
    }

    /// Never past the buffer, whoever asks: `bytes` trusts this.
    fn writable(&self) -> bool {
        !self.tx_sealed.load(Ordering::Relaxed)
    }

    fn set_len(&self, len: usize) {
        assert!(self.writable());
        self.tcp_checksum.store(SOFTWARE, Ordering::Relaxed);
        self.len.store(len.min(self.capacity), Ordering::Relaxed);
    }

    /// What a holder outside the image may use (`room`): never more than the
    /// buffer.
    fn room(&self) -> usize {
        self.room.load(Ordering::Relaxed)
    }

    /// A module's length: never past its room, so that what it did not write
    /// does not go out with what it did.
    fn set_len_in_room(&self, len: usize) {
        if !self.writable() { return; }
        self.tcp_checksum.store(SOFTWARE, Ordering::Relaxed);
        self.len.store(len.min(self.room()), Ordering::Relaxed);
    }

    fn bytes(&self) -> &[u8] {
        /* The buffer is `capacity` bytes for as long as the frame is, and
         * `len` is never more. */
        unsafe { core::slice::from_raw_parts(self.data.as_ptr(), self.len()) }
    }
}

/// A frame nobody holds: what the pool keeps, and what the allocator has
/// just built.
struct IdleFrame(NonNull<RawFrame>);

/* A pointer, but to something that is nobody else's. */
unsafe impl Send for IdleFrame {}

impl IdleFrame {
    fn header(&self) -> &RawFrame {
        /* Alive until `free`, which takes `self`. */
        unsafe { self.0.as_ref() }
    }

    /// Into somebody's hands, with the one reference that makes it theirs.
    fn activate(self) -> Frame {
        let header = self.header();
        header.next.set(core::ptr::null_mut());
        header.len.store(0, Ordering::Relaxed);
        header.tcp_checksum.store(SOFTWARE, Ordering::Relaxed);
        header.room.store(header.capacity, Ordering::Relaxed);
        header.tx_sealed.store(false, Ordering::Relaxed);
        header.refcount.store(1, Ordering::Release);
        Frame(self.0)
    }

    /// As the word the lockless ring carries.
    fn word(&self) -> usize {
        self.0.as_ptr() as usize
    }

    /// # Safety
    /// `word` is one `word()` gave, of a frame handed to the ring with it and
    /// taken from the ring just now.
    unsafe fn from_word(word: usize) -> Option<IdleFrame> {
        NonNull::new(word as *mut RawFrame).map(IdleFrame)
    }

    /// Back to the allocator, TLB shootdown and all. Which is why the pool
    /// exists.
    fn free(self) {
        if let Some(layout) = RawFrame::layout(self.header().capacity) {
            /* Built by `build` with this same layout, and nobody holds it. */
            unsafe { alloc::alloc::dealloc(self.0.as_ptr() as *mut u8, layout) };
        }
    }
}

/// One reference to a frame. Dropping it gives the reference up, and the
/// last one given up sends the frame back where it came from -- to the pool,
/// or to the allocator for one the pool could not serve.
pub struct Frame(NonNull<RawFrame>);

/* A buffer and a few words about it. What is written through a handle is
 * atomic, or is the queue link -- which only the one queue a frame is on
 * touches -- or is the buffer of a frame so new that nobody else has it. */
unsafe impl Send for Frame {}
unsafe impl Sync for Frame {}

/// Only the recycle queue can recover a writable frame, after
/// checking the frozen reference is unique.
pub(crate) struct FrozenRx(Frame, Option<&'static recycle::Lane>);

pub(crate) struct RxView(Option<FrozenRx>);

/// Credits owned by a GRO run or by a reader returning a batch. Each
/// live view owns one credit between those two transfers. No charge is
/// lost when a connection closes or a run cannot use its full grant.
#[derive(Default)]
pub(crate) struct ViewCredits(usize);

static RX_VIEWS: AtomicUsize = AtomicUsize::new(0);

/// Only the original Frame can enter the TX queue. TCP owns this
/// read-only reference until cumulative ACK or connection teardown.
pub(crate) struct TxPayload(Frame);

impl TxPayload {
    pub(crate) fn bytes(&self) -> &[u8] { self.0.bytes() }

    // Called after cumulative ACK. Only the SQ could still own a
    // reference, and its release follows completion of all DMA reads.
    // If it is still busy, give up this reference without waiting.
    pub(crate) fn try_reuse(self) -> Option<Frame> {
        let h = self.0.header();
        if h.refcount.load(Ordering::Acquire) != 1 { return None; }
        debug_assert!(h.pooled && h.next.get().is_null());
        h.tx_sealed.store(false, Ordering::Relaxed);
        h.set_len(0);
        Some(self.0)
    }

    pub(crate) fn budget() -> usize {
        POOL.frame_count.load(Ordering::Acquire) / 8
    }
}

impl FrozenRx {
    pub(crate) fn bytes(&self) -> &[u8] { self.0.bytes() }
    pub(crate) fn tcp_verified(&self) -> bool { self.0.tcp_verified() }
    pub(crate) fn rx_time(&self) -> Option<u32> { self.0.rx_time() }
}

impl ViewCredits {
    pub(crate) fn reserve(wanted: usize) -> Self {
        if wanted == 0 { return Self(0); }
        let limit = POOL.frame_count.load(Ordering::Acquire) / 8;
        let old = RX_VIEWS.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| {
            (n < limit).then(|| n + wanted.min(limit - n))
        });
        Self(old.map_or(0, |n| wanted.min(limit - n)))
    }

    pub(crate) fn hold(&mut self, frame: &FrozenRx) -> Option<RxView> {
        if self.0 == 0 { return None; }
        let header = frame.0.header();
        if !header.pooled { return None; }
        self.0 -= 1;
        header.refcount.fetch_add(1, Ordering::Relaxed);
        Some(RxView(Some(FrozenRx(Frame(frame.0.0), frame.1))))
    }
}

impl Drop for ViewCredits {
    fn drop(&mut self) {
        if self.0 != 0 { RX_VIEWS.fetch_sub(self.0, Ordering::Relaxed); }
    }
}

impl RxView {
    fn frame(&self) -> &FrozenRx { self.0.as_ref().expect("live RX view") }

    pub(crate) fn lane(&self) -> Option<&'static recycle::Lane> { self.frame().1 }
    pub(crate) fn bytes(&self) -> &[u8] { self.frame().bytes() }
    pub(crate) fn live() -> usize { RX_VIEWS.load(Ordering::Relaxed) }

    /// Take the frame and move its charge to the batch. A partial read
    /// leaves the view in the connection, still charged.
    pub(crate) fn finish(mut self, returned: &mut ViewCredits) -> FrozenRx {
        let frame = self.0.take().expect("live RX view");
        returned.0 += 1;
        frame
    }
}

impl Drop for RxView {
    fn drop(&mut self) {
        // Abort and connection teardown have no reader to take the frame.
        if self.0.is_some() { RX_VIEWS.fetch_sub(1, Ordering::Relaxed); }
    }
}

impl Frame {
    // Called only for a freshly built, unpublished TX frame. A pooled
    // buffer can release its final reference while TCP holds a lock.
    pub(crate) fn seal_tx(&mut self) -> Option<TxPayload> {
        let h = self.header();
        if !h.pooled || !h.writable() || h.refcount.load(Ordering::Relaxed) != 1 { return None; }
        h.tx_sealed.store(true, Ordering::Relaxed);
        h.refcount.fetch_add(1, Ordering::Relaxed);
        Some(TxPayload(Frame(self.0)))
    }

    pub(crate) fn freeze_rx(self, lane: Option<&'static recycle::Lane>) -> FrozenRx {
        FrozenRx(self, lane)
    }

    fn header(&self) -> &RawFrame {
        /* A handle is a reference, and the frame outlives its references. */
        unsafe { self.0.as_ref() }
    }

    /// A frame to transmit, with room for `len` bytes: None for more than
    /// FRAME_CAPACITY, which no device here is given -- nothing sends a
    /// jumbo frame -- and which a frame could not be and stay one run of
    /// physical memory (`RawFrame::build`); counted as `oversized`.
    ///
    /// From the pool whenever it fits one -- a per-CPU cache, no allocator at
    /// all. What the pool cannot serve falls through to the allocator, which
    /// is what this used to be for every frame.
    pub fn alloc_tx(len: usize) -> Option<Frame> {
        if len > FRAME_CAPACITY {
            POOL.oversized.fetch_add(1, Ordering::Relaxed);
            return None;
        }
        POOL.alloc(len)
            .or_else(|| RawFrame::build(len, false, 0).map(IdleFrame::activate))
    }

    /// A frame to receive into, with room for `len` bytes.
    pub fn alloc_rx(len: usize) -> Option<Frame> {
        Self::alloc_tx(len)
    }

    /// During probe only the BSP runs. Bypass its CPU cache when
    /// populating an RX ring on a different node.
    pub fn alloc_rx_on(len: usize, node: usize) -> Option<Frame> {
        if len <= FRAME_CAPACITY && POOL.split.load(Ordering::Acquire) {
            if let Some(frame) = POOL.pop_on(node) { return Some(frame); }
        }
        Self::alloc_rx(len)
    }

    /// Once the NIC has returned ownership, start fetching the metadata
    /// and the packet header in parallel. RawFrame::build places the data
    /// immediately after the header, so neither hint waits on a load.
    #[inline]
    pub fn prefetch_rx(&self) {
        let header = self.0.as_ptr();
        kcore::cpu::prefetch_read(header);
        kcore::cpu::prefetch_read(header.wrapping_add(1));
    }

    pub fn len(&self) -> usize {
        self.header().len()
    }

    /// How many bytes are in it, from now on: a driver's, once the hardware
    /// has said how much it received, or a sender's, before it fills them in.
    /// Never past the buffer.
    pub fn set_len(&mut self, len: usize) {
        self.header().set_len(len);
    }

    /// Bytes it has room for.
    pub fn capacity(&self) -> usize {
        self.header().capacity
    }

    /// What a module may write and send of it (`RawFrame::room`).
    pub fn room(&self) -> usize {
        self.header().room()
    }

    /// Its length as a module sets it: never past its room.
    pub fn set_len_in_room(&mut self, len: usize) {
        self.header().set_len_in_room(len);
    }

    /// A frame a module asks for to send, with room for `len` bytes: those
    /// zeroed, and its room -- what the module may write and send of it --
    /// no more. The pool gives a frame back as its last user left it:
    /// another connection's bytes, a guest's, a packet off the wire; a
    /// module that padded a short frame by its length, or wrote less than it
    /// sent, put them on the wire. The image's own senders write every byte
    /// they send and are given their frames as they are.
    pub fn alloc_for_module(len: usize) -> Option<Frame> {
        let mut frame = Frame::alloc_tx(len)?;
        let room = len.min(frame.capacity());
        frame.data_raw_mut(room).fill(0);
        frame.header().room.store(room, Ordering::Relaxed);
        Some(frame)
    }

    /// Only after a hardware completion verified this particular frame.
    /// Any mutable access or length change invalidates that observation.
    pub fn mark_tcp_verified(&mut self) {
        self.header().tcp_checksum.store(RX_VERIFIED, Ordering::Relaxed);
    }

    pub(crate) fn tcp_verified(&self) -> bool {
        self.header().tcp_checksum.load(Ordering::Relaxed) == RX_VERIFIED
    }

    /// Record the host's first observation of this completion and the
    /// start of its most recent empty check, both in boot ns. For short
    /// frames only. They always undergo software checksum verification.
    pub fn mark_rx_time(&mut self, seen: u64, empty: u64) {
        let h = self.header();
        h.rx_time.store(crate::tcp::timing::pack(seen, empty), Ordering::Relaxed);
        h.tcp_checksum.store(RX_TIMED, Ordering::Relaxed);
    }

    pub(crate) fn rx_time(&self) -> Option<u32> {
        let h = self.header();
        (h.tcp_checksum.load(Ordering::Relaxed) == RX_TIMED).then(|| h.rx_time.load(Ordering::Relaxed))
    }

    pub(crate) fn request_tcp_checksum(&mut self, fresh: bool) {
        self.header().tcp_checksum.store(if fresh { TX_SEGMENT } else { TX_REQUEST }, Ordering::Relaxed);
    }

    /// The driver can still send this as an ordinary checksummed frame.
    pub fn tcp_segment(&self) -> bool {
        self.header().tcp_checksum.load(Ordering::Relaxed) == TX_SEGMENT
    }

    pub(crate) fn set_tcp_group(&mut self, n: usize) {
        assert!(self.tcp_segment() && (2..=MAX_BULK).contains(&n));
        self.header().tcp_checksum.store(TX_BULK + (n - 2) as u8, Ordering::Relaxed);
    }

    /// One for an ordinary packet. A larger value includes the head.
    pub fn tcp_group(&self) -> usize {
        group_len(self.header().tcp_checksum.load(Ordering::Relaxed))
    }

    /// The driver must honor this even after the setting is switched off.
    pub fn needs_tcp_checksum(&self) -> bool {
        self.header().tcp_checksum.load(Ordering::Relaxed) >= TX_REQUEST
    }

    /// Where a device is pointed to read or write the buffer.
    pub fn data_phys(&self) -> u64 {
        self.header().data_phys as u64
    }

    pub fn bytes(&self) -> &[u8] {
        self.header().bytes()
    }

    /// The frame's contents -- `len()` bytes -- to write in place.
    ///
    /// For whoever is the only one looking at the bytes: a sender filling in
    /// a frame it has just allocated, or a listener answering in the frame it
    /// kept, which the receive path holds a reference to and never reads
    /// again.
    pub fn data_mut(&mut self) -> &mut [u8] {
        assert!(self.header().writable());
        self.header().tcp_checksum.store(SOFTWARE, Ordering::Relaxed);
        let header = self.header();
        /* The buffer is `capacity` bytes for as long as the frame is, and
         * `len` is never more. */
        unsafe { core::slice::from_raw_parts_mut(header.data.as_ptr(), header.len()) }
    }

    /// The buffer itself, up to `capacity` bytes of it -- fewer if it has
    /// room for fewer: for writing into a fresh frame before `set_len`.
    pub fn data_raw_mut(&mut self, capacity: usize) -> &mut [u8] {
        assert!(self.header().writable());
        self.header().tcp_checksum.store(SOFTWARE, Ordering::Relaxed);
        let header = self.header();
        let len = capacity.min(header.capacity);
        unsafe { core::slice::from_raw_parts_mut(header.data.as_ptr(), len) }
    }


    /// The whole of `data` as the frame's contents. False when it has no
    /// room for that much.
    pub fn fill(&mut self, data: &[u8]) -> bool {
        let header = self.header();
        if !header.writable() || data.len() > header.capacity {
            return false;
        }
        /* Within the buffer, by the check above. */
        unsafe {
            core::ptr::copy_nonoverlapping(data.as_ptr(), header.data.as_ptr(), data.len());
        }
        header.set_len(data.len());
        true
    }

    /// The word a listener is lent the frame by, for the length of a call:
    /// no reference goes with it -- `kernel_netframe_get` is how the listener
    /// takes one.
    pub fn as_lent(&self) -> usize {
        self.0.as_ptr() as usize
    }

    /// The reference as the word a driver or a listener knows it by. Not
    /// given up: `from_handle` takes it back.
    pub fn into_handle(self) -> usize {
        let handle = self.0.as_ptr() as usize;
        core::mem::forget(self);
        handle
    }

    /// # Safety
    /// `handle` is a reference `into_handle` gave out -- or 0 -- that its
    /// holder gives up here, of a frame that is on no queue.
    pub unsafe fn from_handle(handle: usize) -> Option<Frame> {
        NonNull::new(handle as *mut RawFrame).map(Frame)
    }
}

impl Drop for Frame {
    fn drop(&mut self) {
        let header = self.header();
        if header.refcount.fetch_sub(1, Ordering::AcqRel) != 1 {
            return;
        }

        /* That was the last reference: nobody holds it now. */
        let pooled = header.pooled;
        let idle = IdleFrame(self.0);
        if pooled {
            POOL.release(idle);
        } else {
            idle.free();
        }
    }
}

/* ---- a queue of frames ---- */

/// Frames threaded through their own links, so that queueing one allocates
/// nothing. A device only ever adds at the end, takes from the front, or
/// moves the lot, so a queue with a tail pointer does everything a doubly
/// linked list would -- and can live in a `static`, which a self-referential
/// circular list cannot.
///
/// The queue holds the reference of every frame on it: `push` takes a
/// `Frame` and `pop` gives one back.
pub struct FrameQueue {
    head: Option<NonNull<RawFrame>>,
    tail: Option<NonNull<RawFrame>>,
    count: usize,
}

/* As a `Frame` is: the queue is the handles of what is on it. */
unsafe impl Send for FrameQueue {}

impl FrameQueue {
    pub const fn new() -> FrameQueue {
        FrameQueue { head: None, tail: None, count: 0 }
    }

    pub fn is_empty(&self) -> bool {
        self.head.is_none()
    }

    pub fn len(&self) -> usize {
        self.count
    }

    pub fn push(&mut self, frame: Frame) {
        let raw = frame.0;
        /* The reference is the queue's from here. */
        core::mem::forget(frame);

        /* A frame in somebody's hands is on no queue, so its link is this
         * queue's to write -- and the tail's is, the tail being on this
         * one. */
        unsafe { raw.as_ref() }.next.set(core::ptr::null_mut());
        match self.tail {
            Some(tail) => unsafe { tail.as_ref() }.next.set(raw.as_ptr()),
            None => self.head = Some(raw),
        }
        self.tail = Some(raw);
        self.count += 1;
    }

    pub fn pop(&mut self) -> Option<Frame> {
        let raw = self.head?;

        /* On this queue, so alive and its link this queue's. */
        let next = unsafe { raw.as_ref() }.next.replace(core::ptr::null_mut());
        self.head = NonNull::new(next);
        if self.head.is_none() {
            self.tail = None;
        }
        self.count -= 1;

        /* The queue's reference, handed on. */
        Some(Frame(raw))
    }

    /// The first frame's bytes, left on the queue for a classifier that
    /// decides which of several transmit lanes should take the run with it.
    pub fn peek_bytes(&self) -> Option<&[u8]> {
        self.first().map(RawFrame::bytes)
    }

    fn first(&self) -> Option<&RawFrame> {
        // The queue holds the reference until a mutable borrow pops it.
        self.head.map(|frame| unsafe { frame.as_ref() })
    }

    pub(crate) fn peek_segment(&self) -> Option<&[u8]> {
        self.first().filter(|f| f.tcp_checksum.load(Ordering::Relaxed) == TX_SEGMENT)
            .map(RawFrame::bytes)
    }

    pub(crate) fn front_count(&self) -> usize {
        self.first().map_or(0, |f| group_len(f.tcp_checksum.load(Ordering::Relaxed)))
    }

    /// Everything, in one move, leaving this one empty.
    pub fn take(&mut self) -> FrameQueue {
        core::mem::replace(self, FrameQueue::new())
    }
}

impl Drop for FrameQueue {
    fn drop(&mut self) {
        while let Some(frame) = self.pop() {
            drop(frame);
        }
    }
}

/* ---- the pool ---- */

/// One CPU's cache: frames released here, waiting to be handed out here.
struct Cache {
    frames: [Option<IdleFrame>; CACHE_SIZE],
    count: usize,
}

impl ConstInit for Cache {
    const INIT: Self = Cache { frames: [const { None }; CACHE_SIZE], count: 0 };
}

/// What the shell may know about a cache it cannot look into: the cache is
/// its CPU's alone, so its CPU leaves the numbers out here.
///
/// Counted per CPU rather than in a shared atomic: one increment per packet
/// on a line every CPU writes would put back exactly the contention this
/// pool exists to remove.
#[repr(align(64))]
struct CacheSeen {
    held: LocalCounter,
    hits: LocalCounter,
}

impl ConstInit for CacheSeen {
    const INIT: Self = CacheSeen { held: LocalCounter::new(), hits: LocalCounter::new() };
}

pub struct FramePool {
    /// Behind the caches, and what says the pool is set up
    ring: Once<LocklessRing>,
    split: AtomicBool,
    other: [Once<LocklessRing>; 16],
    frame_count: AtomicUsize,
    cache: CpuLocal<Cache>,
    seen: PerCpu<CacheSeen>,

    alloc_misses: AtomicUsize,
    oversized: AtomicUsize,
    ring_refills: AtomicUsize,
    ring_flushes: AtomicUsize,
    /// Frames the ring would not take back -- refused for longer than a
    /// release tried, by a pop half-way through on another CPU -- and so
    /// left out of the pool for good: one fewer, counted rather than gone
    /// without a word.
    lost: AtomicUsize,
}

/// How many times a frame's way back onto the ring is tried before it is
/// counted lost: enough for a pop on another CPU to finish, and no wait for
/// good, on a path that may be an interrupt's.
const RING_PUSH_TRIES: usize = 64;

pub static POOL: FramePool = FramePool {
    ring: Once::new(),
    split: AtomicBool::new(false),
    other: [const { Once::new() }; 16],
    frame_count: AtomicUsize::new(0),
    cache: CpuLocal::new(),
    seen: PerCpu::new(),
    alloc_misses: AtomicUsize::new(0),
    oversized: AtomicUsize::new(0),
    ring_refills: AtomicUsize::new(0),
    ring_flushes: AtomicUsize::new(0),
    lost: AtomicUsize::new(0),
};

impl FramePool {
    pub fn is_ready(&self) -> bool {
        self.ring.get().is_some()
    }

    /// Build `count` frames, once, at boot; 0 asks for the default, which is
    /// what boot passes unless `netframes=N` was given.
    pub fn setup(&self, count: usize) -> bool {
        let count = if count == 0 { DEFAULT_FRAME_COUNT } else { count };
        self.setup_ring(count, 0)
    }

    fn home(&self, node: usize) -> u8 {
        if self.other.get(node).is_some_and(|r| r.get().is_some()) { node as u8 + 1 } else { 0 }
    }

    fn for_home(&self, home: u8) -> &Once<LocklessRing> {
        if home == 0 { &self.ring } else { &self.other[usize::from(home - 1)] }
    }

    fn pop_on(&self, node: usize) -> Option<Frame> {
        let word = self.for_home(self.home(node)).get()?.pop()?;
        // SAFETY: every ring holds only IdleFrames built here or returned
        // after their last reference, just like the normal cache refill.
        unsafe { IdleFrame::from_word(word) }.map(IdleFrame::activate)
    }

    fn ring_len(&self) -> usize {
        let main = self.ring.get().map_or(0, |r| r.len());
        main + self.other.iter().filter_map(Once::get).map(LocklessRing::len).sum::<usize>()
    }

    fn setup_ring(&self, count: usize, home: u8) -> bool {
        let target = self.for_home(home);
        if self.is_ready() || target.get().is_some() || count < 2 || count > 65536 {
            return false;
        }

        /* The ring has to hold every frame at once -- a flush from a full
         * cache must never fail, or a frame would have to go back to the
         * allocator, which is the thing this exists to avoid. */
        let mut capacity = 1;
        while capacity < count {
            capacity *= 2;
        }

        let ring = match LocklessRing::new(capacity) {
            Some(ring) => ring,
            None => {
                klog!(0, "netpool: no ring of {} cells", capacity);
                return false;
            }
        };

        let mut built = 0;
        for _ in 0..count {
            let frame = match RawFrame::build(FRAME_CAPACITY, true, home) {
                Some(frame) => frame,
                None => break,
            };
            if !ring.push(frame.word()) {
                frame.free();
                break;
            }
            built += 1;
        }

        if built == 0 {
            klog!(0, "netpool: not one frame could be built");
            return false;
        }

        if target.set(ring).is_err() {
            /* Two setups at once, and the other one won: its frames are the
             * pool's. These stay in a ring nobody will ever pop. */
            return false;
        }

        self.frame_count.fetch_add(built, Ordering::Release);
        if home != 0 { self.split.store(true, Ordering::Release); }
        klog!(0, "netpool: {} frames of {} bytes, ring capacity {}, {} KiB",
            built, FRAME_CAPACITY, capacity,
            built * (core::mem::size_of::<RawFrame>() + FRAME_CAPACITY) / 1024);
        true
    }

    /// A frame with room for `len` bytes -- no more than FRAME_CAPACITY,
    /// which `Frame::alloc_tx` refuses past -- or None when the pool is
    /// empty, or not made yet: the caller then falls back to the allocator.
    fn alloc(&self, len: usize) -> Option<Frame> {
        let ring = self.ring.get()?;
        debug_assert!(len <= FRAME_CAPACITY);

        /* This CPU's cache, with interrupts off rather than a lock: nothing
         * else touches it, so there is nothing to contend for and no atomic
         * to pay for. */
        let idle = self.cache.with(|cache, cpu| {
            if cache.count == 0 {
                let ring = if self.split.load(Ordering::Acquire) {
                    self.for_home(self.home(kcore::numa::cpu_node(cpu as u32))).get().unwrap_or(ring)
                } else { ring };
                for _ in 0..BATCH {
                    /* What the ring carries is what `setup` and `release`
                     * put in it. */
                    match ring.pop().and_then(|word| unsafe { IdleFrame::from_word(word) }) {
                        Some(idle) => {
                            cache.frames[cache.count] = Some(idle);
                            cache.count += 1;
                        }
                        None => break,
                    }
                }
                if cache.count != 0 {
                    self.ring_refills.fetch_add(1, Ordering::Relaxed);
                }
            }

            let idle = match cache.count {
                0 => None,
                count => {
                    cache.count = count - 1;
                    cache.frames[count - 1].take()
                }
            };

            if let Some(seen) = self.seen.get(cpu) {
                seen.held.set(cache.count);
                if idle.is_some() {
                    seen.hits.add(1);
                }
            }
            idle
        }).flatten();

        match idle {
            Some(idle) => Some(idle.activate()),
            None => {
                if self.split.load(Ordering::Acquire) {
                    // A remote spare is preferable to the allocator.
                    for node in 0..=self.other.len() {
                        if let Some(frame) = self.pop_on(node) { return Some(frame); }
                    }
                }
                self.alloc_misses.fetch_add(1, Ordering::Relaxed);
                None
            }
        }
    }

    /// A frame whose last reference is gone, back to this CPU's cache.
    fn release(&self, idle: IdleFrame) {
        /* A release only happens after the count reached zero, so anything
         * else here means the frame was released twice -- and a frame in the
         * cache twice is handed to two owners. Catch it where it happens
         * rather than where it corrupts. */
        debug_assert!(idle.header().refcount.load(Ordering::Acquire) == 0);

        let home = idle.header().home;
        let ring = match self.for_home(home).get() {
            Some(ring) => ring,
            /* A pooled frame with no pool: there is no such thing, and the
             * allocator is where it came from if there were. */
            None => return idle.free(),
        };

        let mut idle = Some(idle);
        self.cache.with(|cache, cpu| {
            if self.split.load(Ordering::Acquire) && self.home(kcore::numa::cpu_node(cpu as u32)) != home {
                return;
            }
            if cache.count == CACHE_SIZE {
                for _ in 0..BATCH {
                    let top = cache.count - 1;
                    let word = match cache.frames[top].as_ref() {
                        Some(spilled) => spilled.word(),
                        None => break,
                    };
                    if !ring.push(word) {
                        /* Sized so this cannot happen; it stays in the cache
                         * rather than being lost if it somehow does. */
                        break;
                    }
                    /* The ring's now. */
                    cache.frames[top] = None;
                    cache.count = top;
                }
                self.ring_flushes.fetch_add(1, Ordering::Relaxed);
            }

            if cache.count < CACHE_SIZE {
                cache.frames[cache.count] = idle.take();
                cache.count += 1;
            }

            if let Some(seen) = self.seen.get(cpu) {
                seen.held.set(cache.count);
            }
        });

        /* No cache took it -- this CPU has none, or its own would not drain.
         * The ring has room for every frame, but answers full for the
         * moment a pop is half-way through: tried again, then counted. */
        if let Some(idle) = idle {
            let word = idle.word();
            let mut pushed = false;
            for _ in 0..RING_PUSH_TRIES {
                if ring.push(word) {
                    pushed = true;
                    break;
                }
                core::hint::spin_loop();
            }
            if !pushed {
                self.lost.fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    /* ---- what the shell reports ---- */

    fn cached(&self) -> (usize, usize) {
        let mut count = 0;
        let mut hits = 0;
        for seen in self.seen.iter() {
            count += seen.held.get();
            hits += seen.hits.get();
        }
        (count, hits)
    }

    pub fn alloc_misses(&self) -> usize {
        self.alloc_misses.load(Ordering::Relaxed)
    }

    /// Frames a driver is holding: what the pool built, less what it can
    /// account for.
    pub fn in_flight(&self) -> usize {
        let (cached, _) = self.cached();
        self.frame_count.load(Ordering::Acquire).saturating_sub(self.ring_len() + cached)
    }

    pub fn stats(&self) -> Stats {
        let (cached, hits) = self.cached();
        /* The ring's count is a snapshot of two independently moving
         * positions, so what it accounts for can read a little high; clamp
         * rather than report a huge number that is really a negative one. */
        let ring = self.ring_len();
        let total = self.frame_count.load(Ordering::Acquire);
        let held = ring + cached;

        Stats {
            ready: self.is_ready(),
            frames: total,
            capacity: FRAME_CAPACITY,
            in_ring: ring,
            in_caches: cached,
            in_flight: total.saturating_sub(held),
            hits,
            misses: self.alloc_misses.load(Ordering::Relaxed),
            oversized: self.oversized.load(Ordering::Relaxed),
            refills: self.ring_refills.load(Ordering::Relaxed),
            flushes: self.ring_flushes.load(Ordering::Relaxed),
            lost: self.lost.load(Ordering::Relaxed),
        }
    }
}

/// What `netpool` prints.
pub struct Stats {
    pub ready: bool,
    pub frames: usize,
    pub capacity: usize,
    pub in_ring: usize,
    pub in_caches: usize,
    pub in_flight: usize,
    pub hits: usize,
    pub misses: usize,
    pub oversized: usize,
    pub refills: usize,
    pub flushes: usize,
    pub lost: usize,
}

/* ---- what the kernel calls ---- */

/// Boot-only local reserves, before the main ring makes the pool ready.
#[no_mangle]
pub extern "C" fn rust_netframe_pool_add(node: usize, count: usize) -> i32 {
    if node >= POOL.other.len() || count > kcore::system::memory().free_pages as usize / 3 {
        return -1;
    }
    if POOL.setup_ring(count, node as u8 + 1) { 0 } else { -1 }
}

/// Build the pool: 0 built, -1 not.
#[no_mangle]
pub extern "C" fn rust_netframe_pool_setup(count: usize) -> i32 {
    /* Each frame takes a page. On a machine short of
     * RAM (including after a hugepage reservation) use at most a
     * third of what is still free. */
    const FREE_SHARE: usize = 3;
    let limit = kcore::system::memory().free_pages as usize / FREE_SHARE;
    let requested = if count == 0 { DEFAULT_FRAME_COUNT } else { count };
    let target = requested.min(limit);
    if target == 0 || !POOL.setup(target) {
        return -1;
    }
    let built = POOL.frame_count.load(Ordering::Acquire);
    if built < requested {
        klog!(0, "netpool: requested {} frames, memory allowed {}", requested, built);
    }
    /* Exercise reuse before the drivers can fill their receive rings
     * with every pooled frame. Only this CPU uses the pool here. */
    module_frame_selftest();
    0
}

/* ---- what a module calls ----
 *
 * A frame crosses to a module as a word, and it works on it through these
 * (`kcore::net::NetFrame`); a driver, and everything else inside the kernel
 * image, holds a `Frame`. A handle is a reference: whoever was given one
 * either hands it on or gives it up with `kernel_netframe_put`. */

/// A frame somebody outside holds, looked at without taking it.
///
/// # Safety
/// `handle` is 0 or a reference its holder has not given up.
unsafe fn peek<'a>(handle: usize) -> Option<&'a RawFrame> {
    unsafe { (handle as *const RawFrame).as_ref() }
}

/// A frame for a module to send: room for `len` bytes, zeroed, and no more
/// (`Frame::alloc_for_module`).
#[no_mangle]
pub extern "C" fn kernel_netframe_alloc_tx(len: usize) -> usize {
    Frame::alloc_for_module(len).map_or(0, Frame::into_handle)
}

/// # Safety
/// `frame` is 0 or a reference the caller holds.
#[no_mangle]
pub unsafe extern "C" fn kernel_netframe_data(frame: usize) -> *mut u8 {
    unsafe { peek(frame) }.map_or(core::ptr::null_mut(), |frame| {
        if !frame.writable() { return core::ptr::null_mut(); }
        // This pointer permits writes outside the Frame accessors.
        frame.tcp_checksum.store(SOFTWARE, Ordering::Relaxed);
        frame.data.as_ptr()
    })
}

/// # Safety
/// `frame` is 0 or a reference the caller holds.
#[no_mangle]
pub unsafe extern "C" fn kernel_netframe_data_phys(frame: usize) -> u64 {
    unsafe { peek(frame) }.map_or(0, |frame| frame.data_phys as u64)
}

/// # Safety
/// `frame` is 0 or a reference the caller holds.
#[no_mangle]
pub unsafe extern "C" fn kernel_netframe_len(frame: usize) -> usize {
    unsafe { peek(frame) }.map_or(0, RawFrame::len)
}

/// # Safety
/// `frame` is 0 or a reference the caller holds.
#[no_mangle]
pub unsafe extern "C" fn kernel_netframe_capacity(frame: usize) -> usize {
    unsafe { peek(frame) }.map_or(0, RawFrame::room)
}

/// # Safety
/// `frame` is 0 or a reference the caller holds.
#[no_mangle]
pub unsafe extern "C" fn kernel_netframe_set_len(frame: usize, len: usize) {
    if let Some(frame) = unsafe { peek(frame) } {
        frame.set_len_in_room(len);
    }
}

/// One more reference: what a listener takes to keep a frame past its call.
///
/// # Safety
/// `frame` is 0 or a frame alive for the call -- one the caller holds, or
/// was lent.
#[no_mangle]
pub unsafe extern "C" fn kernel_netframe_get(frame: usize) {
    if let Some(frame) = unsafe { peek(frame) } {
        frame.refcount.fetch_add(1, Ordering::AcqRel);
    }
}

/// One fewer. The last one releases the frame.
///
/// # Safety
/// `frame` is 0 or a reference the caller holds, and does not use again.
#[no_mangle]
pub unsafe extern "C" fn kernel_netframe_put(frame: usize) {
    drop(unsafe { Frame::from_handle(frame) });
}

/* ---- the boot's check of a module's frame ---- */

/// The boot's check that a frame a module asks for to send carries nothing
/// of its last user's (`Frame::alloc_for_module`): a pool frame written over
/// whole and given back, then asked for again as a module asks -- the same
/// frame, this CPU's cache handing back what it was given last -- holds
/// zeros where the module may write, says it has room for no more than was
/// asked, and keeps a module's length there. The bytes past its room are
/// still the last user's. Run before the first NIC takes a frame.
fn module_frame_selftest() {
    const _: () = assert!(core::mem::size_of::<RawFrame>() == 64);
    const ASK: usize = 100;
    const STALE: u8 = 0xA5;
    let Some(mut old) = Frame::alloc_tx(FRAME_CAPACITY) else {
        panic!("net frame selftest: no frame to write over");
    };
    let capacity = old.capacity();
    old.data_raw_mut(capacity).fill(STALE);
    old.set_len(capacity);
    old.mark_rx_time(9000, 1000);
    assert!(!old.tcp_verified() && !old.needs_tcp_checksum());
    assert!(old.rx_time().is_some());
    old.set_len(capacity);
    assert!(old.rx_time().is_none());
    old.mark_tcp_verified();
    assert!(old.tcp_verified() && !old.needs_tcp_checksum());
    old.data_mut()[0] = STALE;
    assert!(!old.tcp_verified());
    old.mark_tcp_verified();
    old.set_len(capacity);
    assert!(!old.tcp_verified());
    old.request_tcp_checksum(false);
    assert!(old.needs_tcp_checksum() && !old.tcp_segment());
    old.request_tcp_checksum(true);
    assert!(old.tcp_segment() && old.needs_tcp_checksum());
    old.data_mut()[0] = STALE;
    assert!(!old.tcp_segment() && !old.needs_tcp_checksum());
    old.request_tcp_checksum(true);
    assert!(old.needs_tcp_checksum() && !old.tcp_verified());
    let was = old.as_lent();
    let payload = old.seal_tx().expect("net frame selftest: no pooled TX frame");
    assert!(!old.fill(&[0]));
    old.set_len_in_room(1);
    assert_eq!(old.len(), capacity);
    drop(old);
    assert_eq!(payload.bytes().len(), capacity);
    assert!(payload.bytes().iter().all(|&b| b == STALE));
    let mut again = payload.try_reuse().expect("completed TX frame");
    assert_eq!(again.len(), 0);
    assert!(!again.needs_tcp_checksum());
    again.data_raw_mut(capacity).fill(STALE);
    again.set_len(capacity);
    let busy = again.seal_tx().expect("second TX");
    assert!(busy.try_reuse().is_none());
    assert_eq!(again.bytes().len(), capacity);
    drop(again);

    let Some(mut frame) = Frame::alloc_for_module(ASK) else {
        panic!("net frame selftest: no frame for a module");
    };
    assert!(frame.as_lent() == was, "net frame selftest: frame not reused");
    assert!(!frame.needs_tcp_checksum() && !frame.tcp_verified());
    let capacity = frame.capacity();
    let bytes = frame.data_raw_mut(capacity);
    assert!(bytes[..ASK].iter().all(|&b| b == 0),
        "net frame selftest: a module's frame holds its last user's bytes where it may write");
    assert!(bytes[ASK..].iter().all(|&b| b == STALE),
        "net frame selftest: the bytes past a module's room changed");
    assert!(frame.room() == ASK, "net frame selftest: a module's frame says it has room for {}, not {}",
        frame.room(), ASK);
    frame.set_len_in_room(capacity);
    assert!(frame.len() == ASK, "net frame selftest: a module's length went past its room to {}", frame.len());
    frame.mark_tcp_verified();
    drop(frame);

    /* And the next user of it has the whole buffer again. */
    let Some(next) = Frame::alloc_tx(FRAME_CAPACITY) else {
        panic!("net frame selftest: no frame after");
    };
    assert!(next.as_lent() == was, "net frame selftest: module frame not reused");
    assert!(!next.tcp_verified() && !next.needs_tcp_checksum());
    assert!(next.room() == next.capacity(), "net frame selftest: a module's room outlived its frame");
    klog!(0, "net frame selftest: passed -- a module's frame zeroed in its room of {}, held to it", ASK);
}

/* ---- what `netpool bench` measures ---- */

/// The cycles `rounds` times `held.capacity()` allocations and releases of a
/// frame with room for `len` bytes take on this CPU -- as the image takes one
/// (`alloc_tx`), or as a module does (`alloc_for_module`: its room zeroed) --
/// `held.capacity()` frames held at a time before all are given back: one,
/// and the same frame comes back from this CPU's cache, hot; a ring's worth,
/// and they go through the pool's ring as a transmit ring's frames do. None
/// when the pool runs short.
pub fn bench_alloc(len: usize, module: bool, rounds: usize, held: &mut alloc::vec::Vec<Frame>) -> Option<u64> {
    let at_once = held.capacity();
    let from = kcore::time::cycle_counter();
    for _ in 0..rounds {
        for _ in 0..at_once {
            let frame = if module { Frame::alloc_for_module(len) } else { Frame::alloc_tx(len) };
            /* Within the room `held` was made with: no allocation here. */
            held.push(frame?);
        }
        held.clear();
    }
    Some(kcore::time::cycle_counter().wrapping_sub(from))
}
