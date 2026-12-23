//! A single request from a kernel queue can go straight to the members
//! on kick. Their interrupts wake the original queue, whose reap can
//! complete the request. Nobody waits in either call. The same in-flight
//! state is drained by the worker for backpressure, errors or a deadline.
use core::ops::{Deref, DerefMut};
use core::sync::atomic::{AtomicUsize, Ordering};
use kcore::sync::{Mutex, MutexGuard};
use super::{DmaBuffer, Legs, Request, Run, State, Window};
use super::super::{worker::{Direct, MAX}, BYTES};

struct Flight {
    request: Request,
    legs: Legs,
    run: Run,
}

struct Single {
    window: Window,
    scratch: DmaBuffer,
    flight: Option<Flight>,
}

impl Single {
    fn new() -> Option<Self> {
        Some(Self { window: Window::new(1, MAX)?, scratch: DmaBuffer::new(MAX / BYTES)?, flight: None })
    }
}

struct Inner {
    state: State,
    single: Option<Single>,
}

/// Normal state access must drain the previous command first. Only the
/// two nonblocking paths below can see the state with a live command.
pub(crate) struct Serialized {
    inner: Mutex<Inner>,
    // Entry plus one. Skip taking the state lock on unrelated reaps.
    owner: AtomicUsize,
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
        let single = if mirror { Single::new() } else { None };
        state.direct = single.as_ref().map(|_| true);
        Some(Self { inner: Mutex::new(Inner { state, single })?, owner: AtomicUsize::new(0) })
    }

    pub(in crate::raid) fn lock(&self) -> impl DerefMut<Target = State> + '_ {
        loop {
            let mut inner = self.inner.lock();
            if self.owner.load(Ordering::Relaxed) == 0 { return Ready(inner); }
            let done = self.advance(&mut inner, true).expect("blocking drain");
            drop(inner);
            done.finish();
        }
    }

    fn advance(&self, inner: &mut Inner, wait: bool) -> Option<Request> {
        let single = inner.single.as_mut()?;
        let f = single.flight.as_mut()?;
        let requests = core::slice::from_mut(&mut f.request);
        let legs = core::slice::from_mut(&mut f.legs);
        if !inner.state.issue(requests, legs, &mut single.window, &mut f.run, wait) { return None; }
        inner.state.complete(requests, legs, &mut single.window, f.run.failed, &mut single.scratch);
        let done = single.flight.take()?.request;
        if single.window.pending() != 0 {
            inner.single = None;
            inner.state.direct = None;
        }
        self.owner.store(0, Ordering::Release);
        Some(done)
    }
}

impl Direct {
    /// The caller has exactly one command outstanding. Take it only
    /// when it is also the sole command at the head of the array FIFO.
    pub fn kick(&self, entry: usize) -> bool {
        let gate = &self.0.state;
        let Some(mut inner) = gate.inner.try_lock() else { return false };
        let Inner { state, single } = &mut *inner;
        let Some(single) = single.as_mut() else { return false };
        if let Some(f) = &single.flight { return f.request.entry == Some(entry); }
        if state.direct != Some(true) { return false; }
        let Some(mut request) = self.0.worker.take_one(entry, state.limit(), state.dirty) else {
            return false;
        };
        let mut legs = Legs::default();
        single.window.relay(entry);
        state.prepare(core::slice::from_mut(&mut request), core::slice::from_mut(&mut legs), &mut single.window);
        single.flight = Some(Flight { request, legs, run: Run::new() });
        state.issued = state.issued.saturating_add(1);
        gate.owner.store(entry + 1, Ordering::Release);
        self.progress(inner);
        true
    }

    pub fn collect(&self, entry: usize) {
        let gate = &self.0.state;
        if gate.owner.load(Ordering::Acquire) != entry + 1 { return; }
        let Some(inner) = gate.inner.try_lock() else {
            // A racing administrative or I/O operation may be draining
            // this command. Never lose the last interrupt in that race.
            self.0.worker.notify();
            return;
        };
        if gate.owner.load(Ordering::Relaxed) == entry + 1 { self.progress(inner); }
    }

    fn progress(&self, mut inner: MutexGuard<'_, Inner>) {
        if let Some(done) = self.0.state.advance(&mut inner, false) {
            inner.state.completed = inner.state.completed.saturating_add(1);
            drop(inner);
            done.finish();
        } else if inner.single.as_ref().and_then(|s| s.flight.as_ref())
            .is_some_and(|f| f.run.failed != 0 || f.legs.todo != 0) {
            drop(inner);
            self.0.worker.notify();
        }
    }
}
