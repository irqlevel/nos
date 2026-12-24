//! One kernel queue can drive a mirror from kick and reap. Its physical
//! completions wake that queue. An exclusive operation, including the
//! worker watchdog, drains the same slots if the caller stops reaping.
use core::ops::{Deref, DerefMut};
use core::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use kcore::sync::{Mutex, MutexGuard};
use super::{Pipeline, Request, State, Vec, IO_FLUSH, IO_WRITE, boot_time_ns};
use super::super::{Array, worker::Direct};

struct Inner {
    state: State,
    pipe: Option<Pipeline>,
}

impl Inner {
    fn discard_retired(&mut self) {
        if self.pipe.as_ref().is_some_and(|p| p.live == 0 && p.window.pending() != 0) {
            self.pipe = None;
            self.state.direct = None;
        }
    }
}

pub(crate) struct Serialized {
    inner: Mutex<Inner>,
    // Entry plus one. Skip taking the state lock on unrelated reaps.
    owner: AtomicUsize,
    // The idle worker must not seize a healthy queue every second.
    // Zero asks it to drain immediately on the next notification.
    defer_until: AtomicU64,
}

struct Ready<'a>(MutexGuard<'a, Inner>);
impl Deref for Ready<'_> {
    type Target = State;
    fn deref(&self) -> &State { &self.0.state }
}
impl DerefMut for Ready<'_> {
    fn deref_mut(&mut self) -> &mut State { &mut self.0.state }
}

impl Serialized {
    pub(in crate::raid) fn new(mut state: State, mirror: bool) -> Option<Self> {
        let pipe = if mirror { Pipeline::new() } else { None };
        state.direct = pipe.as_ref().map(|_| true);
        Some(Self { inner: Mutex::new(Inner { state, pipe })?, owner: AtomicUsize::new(0),
            defer_until: AtomicU64::new(0) })
    }

    pub(in crate::raid) fn lock(&self) -> impl DerefMut<Target = State> + '_ {
        Ready(self.exclusive())
    }

    pub(in crate::raid) fn needs_attention(&self) -> bool {
        self.owner.load(Ordering::Acquire) == 0
            || boot_time_ns() >= self.defer_until.load(Ordering::Acquire)
    }

    // Only the idle check may be deferred. A published FIFO prefix or
    // exclusive operation always drains first. Bound deferral by the
    // oldest slot, so a busy sibling cannot hide an abandoned command.
    fn watch(&self, pipe: &Pipeline, now: u64) {
        const SECOND: u64 = 1_000_000_000;
        if self.defer_until.load(Ordering::Relaxed) > now.saturating_add(SECOND / 2) { return; }
        let oldest = super::indices(pipe.live).map(|i| pipe.slots[i].as_ref().unwrap().start)
            .min().unwrap();
        let latest = oldest.saturating_add(super::DEADLINE_NS - 2 * SECOND);
        self.defer_until.store(latest.min(now.saturating_add(SECOND)), Ordering::Release);
    }

    fn exclusive(&self) -> MutexGuard<'_, Inner> {
        loop {
            let mut inner = self.inner.lock();
            if self.owner.load(Ordering::Relaxed) == 0 { return inner; }
            let Inner { state, pipe } = &mut *inner;
            let pipe = pipe.as_mut().unwrap();
            pipe.drain(state);
            let done = pipe.take(state);
            if pipe.live == 0 {
                self.owner.store(0, Ordering::Release);
                inner.discard_retired();
            }
            // No callbacks with the mutex held. Until the last slot is
            // taken, drained prevents a new admission or an inline reap.
            drop(inner);
            done.finish();
        }
    }
}

impl Direct {
    /// Take only a compatible prefix from this entry at the FIFO head.
    /// Any remaining requests go through the worker after a full drain.
    pub fn kick(&self, entry: usize) -> bool {
        let gate = &self.0.state;
        let Some(mut inner) = gate.inner.try_lock() else { return false };
        let Inner { state, pipe } = &mut *inner;
        let Some(pipe) = pipe.as_mut() else { return false };
        let owner = gate.owner.load(Ordering::Relaxed);
        if state.direct != Some(true) || (owner != 0 && owner != entry + 1)
            || pipe.drained || pipe.failed != 0 { return false; }
        let limit = state.limit();
        if limit == 0 { return false; }
        let start = boot_time_ns();
        let worker = &self.0.worker;
        while let Some(req) = worker.take_direct(entry, |r| pipe.accepts(r, limit, state.dirty)
            && state.mapped(r.sector, r.len, r.op == IO_WRITE)) {
            if pipe.live == 0 {
                pipe.window.relay(Some(entry));
                gate.owner.store(entry + 1, Ordering::Release);
            }
            pipe.stage(state, req, start);
            state.issued = state.issued.saturating_add(1);
        }
        if pipe.live == 0 { return false; }
        if pipe.submit != 0 { pipe.issue(state); }
        // Busy with no command to wake us needs the worker's retry timer.
        if pipe.failed != 0 || (pipe.submit != 0 && pipe.window.pending() == 0) {
            gate.defer_until.store(0, Ordering::Release);
            return false;
        }
        gate.watch(pipe, start);
        worker.empty()
    }

    pub fn collect(&self, entry: usize) {
        let gate = &self.0.state;
        if gate.owner.load(Ordering::Acquire) != entry + 1 { return; }
        let Some(mut inner) = gate.inner.try_lock() else {
            self.0.worker.notify();
            return;
        };
        if gate.owner.load(Ordering::Relaxed) != entry + 1 { return; }
        let Inner { state, pipe } = &mut *inner;
        let pipe = pipe.as_mut().unwrap();
        if pipe.drained { return; }
        if pipe.reap() && pipe.submit != 0 && pipe.failed == 0 { pipe.issue(state); }
        if pipe.failed != 0 || (pipe.submit != 0 && pipe.window.pending() == 0) {
            gate.defer_until.store(0, Ordering::Release);
            drop(inner);
            self.0.worker.notify();
            return;
        }
        if pipe.ready == 0 { return; }
        let done = pipe.take(state);
        state.completed = state.completed.saturating_add(1);
        if pipe.live == 0 { gate.owner.store(0, Ordering::Release); }
        drop(inner);
        done.finish();
    }
}

impl Array {
    // The ordered worker shares the same staging, timeout and failure
    // handling. Its callbacks can be arbitrary, so return them to run
    // outside the state lock in the worker's own preallocated vector.
    pub(in crate::raid) fn transfer_batch(&self, requests: &mut Vec<Request>) -> bool {
        if requests[0].op == IO_FLUSH || requests[0].fua { return false; }
        let mut inner = self.state.exclusive();
        let Inner { state, pipe } = &mut *inner;
        let Some(pipe) = pipe.as_mut() else { return false };
        if state.limit() < requests.iter().map(|r| r.len).max().unwrap_or(0) { return false; }
        if requests.iter().any(|r| !state.mapped(r.sector, r.len, r.op == IO_WRITE)) { return false; }
        if requests[0].op == IO_WRITE && !state.dirty && !state.persist(false) { return true; }
        // A temporary conflict (e.g. overlapping writes) can send the
        // next kick to the worker. Hand the last compatible group back
        // to its queue after the barrier, or continuous traffic can keep
        // every later request on the worker indefinitely.
        let resume = requests[0].entry.filter(|&e| state.direct == Some(true)
            && self.worker.enabled() && self.worker.empty()
            && requests.iter().all(|r| r.entry == Some(e)));
        pipe.window.relay(resume);
        let start = boot_time_ns();
        for req in requests.drain(..) { pipe.stage(state, req, start); }
        pipe.issue(state);
        if let Some(entry) = resume.filter(|_| pipe.failed == 0 && pipe.window.pending() != 0) {
            state.issued = state.issued.saturating_add(u64::from(pipe.live.count_ones()));
            self.state.watch(pipe, start);
            self.state.owner.store(entry + 1, Ordering::Release);
            drop(inner);
            // The controller could finish before publication. Explicitly
            // wake the owner again once it can acquire the state lock.
            crate::queue::wake(entry);
            return true;
        }
        pipe.drain(state);
        while pipe.live != 0 { requests.push(pipe.take(state)); }
        inner.discard_retired();
        true
    }
}
