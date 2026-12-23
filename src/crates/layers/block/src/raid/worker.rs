//! One FIFO per array. A flush, a change of direction or overlapping
//! writes end a batch. No callbacks run under either array lock.
use alloc::collections::VecDeque;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, Ordering};
use kcore::block::{PinnedIo, SubmitError, IO_FLUSH, IO_READ, IO_WRITE};
use kcore::dma::DmaBuffer;
use kcore::sync::{Event, IrqSpinLock, TryLock};
use kcore::task::{self, TaskHandle};
use crate::queue::Loan;
use super::{Array, BlockDriver, Disk, Level, ARRAYS, NAMES, SECTOR, BYTES};

const DEPTH: usize = 64;
pub(super) const WIDTH: usize = 32;
pub(super) const MAX: usize = 64 * 1024;

/// Only the exact registered device, never an alias or a partition
/// needing a sector rebase, can accept a whole device-queue buffer.
pub(crate) struct Direct(pub(super) &'static Array);

pub(crate) fn direct(disk: Disk) -> Option<Direct> {
    let i = NAMES.iter().position(|name| *name == disk.name())?;
    let array = ARRAYS[i].get()?;
    (array.level == Level::Mirror && array.worker.enabled() && Disk::open(NAMES[i]) == Some(disk))
        .then_some(Direct(array))
}

impl Direct {
    pub fn submit(&self, entry: usize, sector: u64, len: usize, write: bool, take: impl FnOnce() -> Loan)
        -> Result<(), SubmitError>
    {
        if len == 0 || len > MAX || len % SECTOR != 0
            || sector.checked_add((len / SECTOR) as u64).is_none_or(|end| end > self.0.capacity) {
            return Err(SubmitError::Invalid);
        }
        self.0.worker.push(false, || Request {
            sector, len, op: if write { IO_WRITE } else { IO_READ }, fua: false,
            body: Body::Loan(take()), ok: false, entry: Some(entry),
        })
    }

    pub fn fixed(&self, entry: usize, req: PinnedIo) -> Result<(), SubmitError> {
        let io = req.raw();
        if io.sector.checked_add(u64::from(io.count)).is_none_or(|end| end > self.0.capacity) {
            return Err(SubmitError::Invalid);
        }
        self.0.worker.submit(req, false, Some(entry))
    }
}

pub(super) enum Body {
    Fixed(PinnedIo),
    Loan(Loan),
}

pub(super) struct Request {
    pub sector: u64,
    pub len: usize,
    pub op: u8,
    pub fua: bool,
    pub body: Body,
    pub ok: bool,
    // Only kernel-owned queues can take their own entry back at kick.
    pub entry: Option<usize>,
}

impl Request {
    pub(super) fn joins<'a>(&self, mut batch: impl Iterator<Item = &'a Self> + Clone) -> bool {
        let Some(first) = batch.clone().next() else { return true };
        if first.fua || self.fua || self.op != first.op || self.op == IO_FLUSH { return false; }
        // The disk table or Direct validated both ends before admission.
        self.op == IO_READ || batch.all(|other| {
            self.sector >= other.sector + (other.len / SECTOR) as u64
                || other.sector >= self.sector + (self.len / SECTOR) as u64
        })
    }

    /// Synchronous members, stripes, FUA and maintenance keep their
    /// existing ordering. Fixed addresses always have a private bounce.
    fn single(&mut self, array: &'static Array, page: &mut DmaBuffer) {
        let sector = self.sector;
        let fua = self.fua;
        self.ok = match &mut self.body {
            Body::Fixed(req) => {
                let data = &mut page.as_mut_slice()[..self.len];
                match self.op {
                    IO_FLUSH => array.flush(),
                    IO_WRITE => req.copy(data) && array.write(sector, data, fua),
                    IO_READ => array.read(sector, data) && req.copy(data),
                    _ => false,
                }
            }
            Body::Loan(loan) => {
                let data = &mut loan.data.as_mut_slice()[..self.len];
                if self.op == IO_READ { array.read(sector, data) } else { array.write(sector, data, fua) }
            }
        };
    }

    pub(super) fn finish(self) {
        match self.body {
            Body::Fixed(req) => req.finish(self.ok),
            Body::Loan(loan) => loan.finish(self.ok),
        }
    }
}

struct Fifo {
    entries: VecDeque<Request>,
    // Only the prefix handed over by a kick is the worker's. A wake for
    // maintenance or a timeout cannot steal requests before their doorbell.
    ready: usize,
    executing: bool,
}

impl Fifo {
    fn publish(&mut self) { self.ready = self.entries.len(); }
}

pub(super) struct Worker {
    pending: IrqSpinLock<Fifo>,
    enabled: AtomicBool,
    wake: Event,
    task: TryLock<Option<TaskHandle>>,
}

impl Worker {
    pub fn new() -> Option<Self> {
        let mut pending = VecDeque::new();
        pending.try_reserve_exact(DEPTH).ok()?;
        let fifo = Fifo { entries: pending, ready: 0, executing: false };
        Some(Self { pending: IrqSpinLock::new(fifo), enabled: AtomicBool::new(false),
            wake: Event::new()?, task: TryLock::new(None) })
    }

    pub fn start(&'static self, array: &'static Array) -> bool {
        let Some(mut slot) = self.task.try_lock() else { return false };
        if slot.is_some() { return self.enabled(); }
        let Some(page) = DmaBuffer::new(MAX / BYTES) else { return false };
        let mut batch = Vec::new();
        if batch.try_reserve_exact(WIDTH).is_err() { return false; }
        *slot = task::spawn_with("raid-io", (array, page, batch), run);
        if slot.is_some() {
            self.enabled.store(true, Ordering::Release);
            self.wake.signal();
        }
        slot.is_some()
    }

    pub fn enabled(&self) -> bool { self.enabled.load(Ordering::Acquire) }

    fn push(&self, kick: bool, take: impl FnOnce() -> Request) -> Result<(), SubmitError> {
        let mut pending = self.pending.lock();
        if !self.enabled() { return Err(SubmitError::Unsupported); }
        if pending.entries.len() == DEPTH {
            pending.publish();
            drop(pending);
            self.notify();
            return Err(SubmitError::Busy);
        }
        pending.entries.push_back(take());
        // Kernel queues ring their own doorbell. Publishing an arbitrary
        // prefix here would split deep submissions before their kick.
        let full = pending.entries.len() == DEPTH || (pending.entries.back().unwrap().entry.is_none()
            && pending.entries.len() - pending.ready >= WIDTH);
        if kick || full { pending.publish(); }
        drop(pending);
        if kick || full { self.notify(); }
        Ok(())
    }

    // The state lock is held. A batch that left the FIFO but has not
    // finished yet still precedes this request.
    pub(super) fn take_direct(&self, entry: usize, accepts: impl FnOnce(&Request) -> bool)
        -> Option<Request>
    {
        let mut pending = self.pending.lock();
        if pending.ready != 0 || !self.enabled() || pending.executing { return None; }
        let r = pending.entries.front()?;
        if r.entry != Some(entry) || !accepts(r) { return None; }
        pending.entries.pop_front()
    }

    pub(super) fn empty(&self) -> bool { self.pending.lock().entries.is_empty() }

    pub fn submit(&self, req: PinnedIo, kick: bool, entry: Option<usize>) -> Result<(), SubmitError> {
        let io = req.raw();
        match io.op {
            IO_FLUSH if io.count == 0 => (),
            IO_READ | IO_WRITE if io.count != 0 && io.count as usize <= MAX / SECTOR
                && io.phys % 4 == 0 && io.phys.checked_add(u64::from(io.count) * SECTOR as u64).is_some() => (),
            _ => return Err(SubmitError::Invalid),
        }
        self.push(kick, || {
            let io = req.raw();
            Request { sector: io.sector, len: io.count as usize * SECTOR, op: io.op,
                fua: io.fua != 0, body: Body::Fixed(req), ok: false, entry }
        })
    }

    pub fn kick(&self) {
        self.pending.lock().publish();
        self.notify();
    }

    pub fn notify(&self) { self.wake.signal(); }

    pub fn stop(&self) {
        {
            let mut pending = self.pending.lock();
            pending.publish();
            self.enabled.store(false, Ordering::Release);
        }
        self.wake.signal();
        let task = self.task.try_lock().and_then(|mut slot| slot.take());
        drop(task);
    }
}

fn run((array, mut page, mut batch): (&'static Array, DmaBuffer, Vec<Request>)) {
    let worker = &array.worker;
    worker.wake.wait();
    let mut budget = 0;
    loop {
        {
            let mut pending = worker.pending.lock();
            if pending.entries.is_empty() && !worker.enabled() { break; }
            while pending.ready != 0 && batch.len() < WIDTH
                && pending.entries.front().is_some_and(|next| next.joins(batch.iter())) {
                batch.push(pending.entries.pop_front().unwrap());
                pending.ready -= 1;
            }
            pending.executing = !batch.is_empty();
        }
        if worker.enabled() && (!batch.is_empty() || array.state.needs_attention())
            && array.background(&mut page) {
            budget += 1;
            if budget == 16 {
                budget = 0;
                if batch.is_empty() { worker.wake.wait_for(kcore::time::Duration::from_millis(1)); }
            }
        } else if batch.is_empty() && worker.enabled() {
            if array.level == Level::Mirror {
                // Pick up a direct request even if its owner never
                // reaps again or its controller never interrupts.
                worker.wake.wait_for(kcore::time::Duration::from_secs(1));
            } else {
                worker.wake.wait();
            }
        }
        if batch.is_empty() { continue; }
        if !array.transfer_batch(&mut batch) {
            for req in &mut batch { req.single(array, &mut page); }
        }
        worker.pending.lock().executing = false;
        for req in batch.drain(..) { req.finish(); }
    }
}
