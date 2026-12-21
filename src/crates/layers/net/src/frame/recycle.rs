//! Repost unique bulk TCP buffers on their original hardware queue.
//! A connection or reader may still own a reference. Only the last
//! holder can put a frame here, with normal pool release as fallback.
use super::{Frame, FrozenRx, POOL};
use crate::device::RX_LANES;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use kcore::sync::IrqSpinLock;

const LIMIT: usize = 192;
// Reserve capacity across devices at enable time, never per packet.
static RESERVED: AtomicUsize = AtomicUsize::new(0);

pub(crate) struct Lane {
    frames: IrqSpinLock<Vec<Frame>>,
    hits: AtomicUsize,
    misses: AtomicUsize,
}

impl Lane {
    const fn new() -> Self {
        Self { frames: IrqSpinLock::new(Vec::new()),
               hits: AtomicUsize::new(0), misses: AtomicUsize::new(0) }
    }

    /// The caller still owns every slot we leave occupied. In
    /// particular a shared or non-pool frame drops outside our lock.
    pub(crate) fn put(&self, batch: &mut [Option<FrozenRx>]) {
        let mut frames = self.frames.lock();
        for entry in batch {
            if frames.len() == frames.capacity() { break; }
            let Some(frame) = entry.as_ref() else { continue };
            if !frame.1.is_some_and(|lane| core::ptr::eq(lane, self)) { continue; }
            let header = frame.0.header();
            // The input group has stopped loaning this frame. If the
            // reader runs first it can still see the group's reference.
            // Neither side can issue a new loan after uniqueness here.
            if header.pooled && header.refcount.load(Ordering::Acquire) == 1 {
                frames.push(entry.take().expect("checked RX frame").0);
            }
        }
    }

    fn take(&self, dest: &mut [Option<Frame>]) -> usize {
        let mut frames = self.frames.lock();
        let n = dest.len().min(frames.len());
        for slot in &mut dest[..n] {
            assert!(slot.is_none(), "occupied RX spare");
            *slot = frames.pop();
        }
        drop(frames);
        for slot in &dest[..n] {
            let frame = slot.as_ref().expect("RX spare");
            let h = frame.header();
            debug_assert_eq!(h.refcount.load(Ordering::Relaxed), 1);
            h.len.store(0, Ordering::Relaxed);
            h.room.store(h.capacity, Ordering::Relaxed);
            h.tcp_checksum.store(super::SOFTWARE, Ordering::Relaxed);
        }
        self.hits.fetch_add(n, Ordering::Relaxed);
        if n < dest.len() { self.misses.fetch_add(dest.len() - n, Ordering::Relaxed); }
        n
    }
}

pub(crate) struct Recycle {
    lanes: [Lane; RX_LANES],
    count: AtomicUsize,
    enabled: AtomicBool,
    budget: IrqSpinLock<usize>,
}

impl Recycle {
    pub(crate) const fn new() -> Self {
        Self { lanes: [const { Lane::new() }; RX_LANES], count: AtomicUsize::new(0),
               enabled: AtomicBool::new(false), budget: IrqSpinLock::new(0) }
    }

    pub(crate) fn register(&self, lanes: usize) {
        self.count.store(lanes, Ordering::Release);
    }

    pub(crate) fn lane(&'static self, index: usize) -> Option<&'static Lane> {
        self.enabled.load(Ordering::Acquire).then_some(&self.lanes[index])
    }

    pub(crate) fn take(&self, lane: usize, dest: &mut [Option<Frame>]) -> usize {
        if !self.enabled.load(Ordering::Acquire) || dest.is_empty() { return 0; }
        self.lanes[lane].take(dest)
    }

    pub(crate) fn set(&self, on: bool) -> Result<(), &'static str> {
        let count = self.count.load(Ordering::Acquire);
        if count == 0 { return Err("driver has no RX recycling"); }
        let max = POOL.frame_count.load(Ordering::Acquire) / 8;
        let size = LIMIT.min(max / count);
        let mut replacement: [Vec<Frame>; RX_LANES] = core::array::from_fn(|_| Vec::new());
        if on {
            if size == 0 { return Err("frame pool too small"); }
            for v in &mut replacement[..count] {
                v.try_reserve_exact(size).map_err(|_| "no room for RX spare table")?;
            }
        }
        // The control lock serializes changes. Never hold a lane
        // while taking this lock. Drop old tables and frames afterwards.
        let mut budget = self.budget.lock();
        if on == (*budget != 0) { return Ok(()); }
        if on {
            let total = replacement.iter().map(Vec::capacity).sum::<usize>();
            RESERVED.fetch_update(Ordering::Relaxed, Ordering::Relaxed,
                |used| used.checked_add(total).filter(|&n| n <= max))
                .map_err(|_| "RX spare budget is in use")?;
            *budget = total;
        } else {
            self.enabled.store(false, Ordering::Release);
        }
        for (lane, table) in self.lanes.iter().zip(&mut replacement).take(count) {
            core::mem::swap(&mut *lane.frames.lock(), table);
        }
        if on {
            self.enabled.store(true, Ordering::Release);
        } else {
            RESERVED.fetch_sub(*budget, Ordering::Relaxed);
            *budget = 0;
        }
        drop(budget);
        drop(replacement);
        Ok(())
    }

    pub(crate) fn stats(&self) -> (usize, usize, usize, usize) {
        let (mut live, mut hits, mut misses) = (0, 0, 0);
        for lane in &self.lanes {
            live += lane.frames.lock().len();
            hits += lane.hits.load(Ordering::Relaxed);
            misses += lane.misses.load(Ordering::Relaxed);
        }
        (usize::from(self.enabled.load(Ordering::Acquire)), live, hits, misses)
    }
}
