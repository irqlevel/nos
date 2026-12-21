//! Preserve bulk TX bytes for loss recovery. The ring still accounts
//! for every outstanding byte, including ranges held in immutable frames.
use super::*;
use alloc::collections::VecDeque;
use crate::frame::TxPayload;

pub(super) const COPY: usize = 0;
const GROUP: usize = 1;
pub(super) const SHARE: usize = 2;
pub(super) const REUSE: usize = 3;
const SPARES: usize = 128;
const MAX_PENDING: usize = 512;
static RESERVED: AtomicUsize = AtomicUsize::new(0);

pub(crate) struct Control {
    mode: AtomicUsize,
    grouped: AtomicU64,
    shared: AtomicU64,
    fallback: AtomicU64,
    replayed: AtomicU64,
    reused: AtomicU64,
}

impl Control {
    pub(crate) const fn new() -> Self {
        Self {
            mode: AtomicUsize::new(COPY), grouped: AtomicU64::new(0),
            shared: AtomicU64::new(0), fallback: AtomicU64::new(0),
            replayed: AtomicU64::new(0), reused: AtomicU64::new(0),
        }
    }

    pub(super) fn mode(&self) -> usize { self.mode.load(Ordering::Relaxed) }
    pub(super) fn sharing(&self) -> bool { self.mode() >= SHARE }

    pub(crate) fn status(&self, setting: Option<&str>, out: &mut kcore::cmd::Output) {
        use core::fmt::Write;
        if let Some(value) = setting {
            let mode = match value {
                "save=copy" => COPY,
                "save=group" => GROUP,
                "save=share" => SHARE,
                "save=reuse" => REUSE,
                _ => return,
            };
            self.mode.store(mode, Ordering::Relaxed);
        }
        let _ = writeln!(out, "save={} save_group_bytes={} save_shared_bytes={} save_fallback_bytes={} save_replay_bytes={} save_reserved_global={} save_reused={}",
            self.mode(), self.grouped.load(Ordering::Relaxed), self.shared.load(Ordering::Relaxed),
            self.fallback.load(Ordering::Relaxed), self.replayed.load(Ordering::Relaxed),
            RESERVED.load(Ordering::Relaxed), self.reused.load(Ordering::Relaxed));
    }
}

struct Part {
    at: usize,
    end: usize,
    header: usize,
    frame: TxPayload,
}

impl Part {
    fn bytes(&self) -> &[u8] { &self.frame.bytes()[self.header..] }
}

pub(super) struct Queue {
    parts: VecDeque<Part>,
    limit: usize,
    // These are still charged against limit. Transfer the last reference
    // to the sender so that the ACK path need not touch the frame header.
    spares: Vec<TxPayload>,
    hits: u64,
}

impl Queue {
    // Reserve off the connection lock. A stalled peer can pin at most
    // this many pool buffers regardless of window scaling or MSS.
    pub(super) fn new(enable: bool) -> Self {
        let mut q = Self { parts: VecDeque::new(), limit: 0, spares: Vec::new(), hits: 0 };
        if !enable { return q; }
        let budget = TxPayload::budget();
        let limit = budget.min(MAX_PENDING);
        if limit != 0 && q.parts.try_reserve_exact(limit).is_ok()
            && RESERVED.fetch_update(Ordering::Relaxed, Ordering::Relaxed,
                |used| used.checked_add(limit).filter(|&n| n <= budget)).is_ok()
        {
            q.limit = limit;
            // Lack of spare storage just leaves normal completion.
            let _ = q.spares.try_reserve_exact(limit.min(SPARES));
        }
        q
    }

    pub(super) fn retire(&mut self, head: usize, nic: Option<Nic>) {
        if self.limit == 0 { return; }
        let reuse = nic.is_some_and(|n| n.save.mode() == REUSE);
        if !reuse { self.spares.clear(); }
        while self.parts.front().is_some_and(|p| p.end <= head) {
            let part = self.parts.pop_front().expect("retired TCP frame");
            if reuse && self.spares.len() < SPARES && self.spares.len() < self.spares.capacity() {
                self.spares.push(part.frame);
            }
        }
        debug_assert!(self.parts.len() + self.spares.len() <= self.limit);
    }
}

impl Drop for Queue {
    fn drop(&mut self) {
        if self.limit != 0 {
            self.parts.clear();
            self.spares.clear();
            RESERVED.fetch_sub(self.limit, Ordering::Relaxed);
        }
    }
}

impl Ring {
    pub(super) fn save_group(&mut self, control: &Control, payload: &[u8], share: bool) {
        assert_eq!(self.write(payload), payload.len());
        let counter = if share { &control.fallback } else { &control.grouped };
        counter.fetch_add(payload.len() as u64, Ordering::Relaxed);
    }

    pub(super) fn can_share(&mut self, count: usize, reuse: bool) -> bool {
        let Some(bulk) = &mut self.bulk else { return false };
        if !reuse { bulk.saved.spares.clear(); }
        // Each allocation consumes a spare first. Pending data and
        // remaining spares together never exceed the original budget.
        count <= bulk.saved.limit - bulk.saved.parts.len()
    }

    pub(super) fn tx_frame(&mut self, len: usize, reuse: bool) -> Option<Frame> {
        if reuse {
            if let Some(bulk) = &mut self.bulk {
                let queue = &mut bulk.saved;
                if let Some(f) = queue.spares.pop().and_then(TxPayload::try_reuse) {
                    if f.capacity() >= len {
                        queue.hits += 1;
                        return Some(f);
                    }
                }
            }
        }
        Frame::alloc_tx(len)
    }

    // The SQ gets the original frames in the same order. Only storage
    // for the initial send is shared. Replays always build new frames.
    pub(super) fn save_frames(&mut self, control: &Control, mut built: FrameQueue, batch: &mut FrameQueue,
                              first: usize, payload: &[u8]) {
        let start = self.tail;
        let mut shared = 0;
        while let Some(mut f) = built.pop() {
            let header = if self.tail == start { f.len() - first } else { 0 };
            let len = f.len() - header;
            if let Some(frame) = f.seal_tx() {
                let queue = &mut self.bulk.as_mut().expect("bulk TX ring").saved;
                debug_assert!(queue.parts.len() < queue.limit);
                queue.parts.push_back(Part { at: self.tail, end: self.tail + len, header, frame });
                self.commit(len);
                shared += len;
            } else {
                // A heap-backed frame cannot be released under the ACK lock.
                let at = self.tail - start;
                assert_eq!(self.write(&payload[at..at + len]), len);
            }
            batch.push(f);
        }
        assert_eq!(self.tail - start, payload.len());
        let queue = &mut self.bulk.as_mut().expect("bulk TX ring").saved;
        debug_assert!(queue.parts.len() + queue.spares.len() <= queue.limit);
        if queue.hits != 0 {
            control.reused.fetch_add(core::mem::take(&mut queue.hits), Ordering::Relaxed);
        }
        control.shared.fetch_add(shared as u64, Ordering::Relaxed);
        if shared != payload.len() {
            control.fallback.fetch_add((payload.len() - shared) as u64, Ordering::Relaxed);
        }
    }

    // A partial ACK can put head in the middle of the first frame.
    // Copy gaps from the ordinary ring and never read its stale bytes
    // underneath an outstanding frame, including across ring wrap.
    pub(super) fn retransmit(&self, dst: &mut [u8], offset: usize, nic: Option<Nic>) -> usize {
        let Some(bulk) = &self.bulk else { return self.peek(dst, offset) };
        if bulk.saved.parts.is_empty() { return self.peek(dst, offset); }
        let len = dst.len().min(self.used().saturating_sub(offset));
        if len == 0 { return 0; }
        let start = self.head + offset;
        let mut done = 0;
        let mut replayed = 0;
        for part in &bulk.saved.parts {
            if part.at >= start + len { break; }
            if part.end <= start + done { continue; }
            if start + done < part.at {
                let gap = part.at - start;
                let copied = self.peek(&mut dst[done..gap], offset + done);
                assert_eq!(copied, gap - done);
                done = gap;
            }
            let bytes = &part.bytes()[start + done - part.at..];
            let n = bytes.len().min(len - done);
            dst[done..done + n].copy_from_slice(&bytes[..n]);
            done += n;
            replayed += n;
            if done == len { break; }
        }
        if replayed != 0 {
            if let Some(nic) = nic { nic.save.replayed.fetch_add(replayed as u64, Ordering::Relaxed); }
        }
        done + self.peek(&mut dst[done..len], offset + done)
    }
}
