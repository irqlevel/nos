//! One FIFO per array. A flush, a change of direction or overlapping
//! writes end a batch. No callbacks run under either array lock.
use alloc::collections::VecDeque;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, Ordering};
use kcore::block::{PinnedIo, SubmitError, IO_FLUSH, IO_READ, IO_WRITE};
use kcore::dma::DmaBuffer;
use kcore::sync::{Event, IrqSpinLock, TryLock};
use kcore::task::{self, TaskHandle};
use crate::queue::{Loan, Window};
use super::{Array, BlockDriver, Disk, Level, ARRAYS, NAMES, SECTOR, BYTES};

const DEPTH: usize = 64;
pub(super) const WIDTH: usize = 16;
pub(super) const MAX: usize = 64 * 1024;

/// Only the exact registered device, never an alias or a partition
/// needing a sector rebase, can accept a whole device-queue buffer.
pub(crate) struct Direct(&'static Array);

pub(crate) fn direct(disk: Disk) -> Option<Direct> {
    let i = NAMES.iter().position(|name| *name == disk.name())?;
    let array = ARRAYS[i].get()?;
    (array.level == Level::Mirror && array.worker.enabled() && Disk::open(NAMES[i]) == Some(disk))
        .then_some(Direct(array))
}

impl Direct {
    pub fn submit(&self, sector: u64, len: usize, write: bool, take: impl FnOnce() -> Loan)
        -> Result<(), SubmitError>
    {
        if len == 0 || len > MAX || len % SECTOR != 0
            || sector.checked_add((len / SECTOR) as u64).is_none_or(|end| end > self.0.capacity) {
            return Err(SubmitError::Invalid);
        }
        self.0.worker.push(false, || Request {
            sector, len, op: if write { IO_WRITE } else { IO_READ }, fua: false,
            body: Body::Loan(take()), ok: false,
        })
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
}

impl Request {
    fn joins(&self, batch: &[Self]) -> bool {
        let Some(first) = batch.first() else { return true };
        if first.fua || self.fua || self.op != first.op || self.op == IO_FLUSH { return false; }
        // The disk table or Direct validated both ends before admission.
        self.op == IO_READ || batch.iter().all(|other| {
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

    fn finish(self) {
        match self.body {
            Body::Fixed(req) => req.finish(self.ok),
            Body::Loan(loan) => loan.finish(self.ok),
        }
    }
}

pub(super) struct Worker {
    pending: IrqSpinLock<VecDeque<Request>>,
    enabled: AtomicBool,
    wake: Event,
    task: TryLock<Option<TaskHandle>>,
}

impl Worker {
    pub fn new() -> Option<Self> {
        let mut pending = VecDeque::new();
        pending.try_reserve_exact(DEPTH).ok()?;
        Some(Self { pending: IrqSpinLock::new(pending), enabled: AtomicBool::new(false),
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
        if pending.len() == DEPTH {
            drop(pending);
            self.notify();
            return Err(SubmitError::Busy);
        }
        pending.push_back(take());
        let full = pending.len() == WIDTH;
        drop(pending);
        if kick || full { self.notify(); }
        Ok(())
    }

    pub fn submit(&self, req: PinnedIo, kick: bool) -> Result<(), SubmitError> {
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
                fua: io.fua != 0, body: Body::Fixed(req), ok: false }
        })
    }

    pub fn notify(&self) { self.wake.signal(); }

    pub fn stop(&self) {
        {
            let _guard = self.pending.lock();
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
    let mut window = None;
    let mut allocate = array.level == Level::Mirror;
    loop {
        {
            let mut pending = worker.pending.lock();
            if pending.is_empty() && !worker.enabled() { break; }
            while batch.len() < WIDTH && pending.front().is_some_and(|next| next.joins(&batch)) {
                if let Some(req) = pending.pop_front() { batch.push(req); }
            }
        }
        if worker.enabled() && array.background(&mut page) {
            budget += 1;
            if budget == 16 {
                budget = 0;
                if batch.is_empty() { worker.wake.wait_for(kcore::time::Duration::from_millis(1)); }
            }
        } else if batch.is_empty() && worker.enabled() {
            worker.wake.wait();
        }
        if batch.is_empty() { continue; }
        if allocate {
            allocate = false;
            window = Window::new(WIDTH, MAX);
        }
        if !array.transfer_batch(&mut batch, &mut window, &mut page) {
            for req in &mut batch { req.single(array, &mut page); }
        }
        for req in batch.drain(..) { req.finish(); }
    }
}
