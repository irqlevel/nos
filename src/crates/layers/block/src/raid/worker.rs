//! A bounded FIFO for guest and module submissions. Admission never
//! sleeps or allocates. The worker completes outside both the queue lock
//! and the array mutex. A flush cannot overtake preceding requests.
use alloc::collections::VecDeque;
use core::sync::atomic::{AtomicBool, Ordering};
use kcore::block::{PinnedIo, SubmitError, IO_FLUSH, IO_READ, IO_WRITE};
use kcore::dma::DmaBuffer;
use kcore::sync::{Event, IrqSpinLock, TryLock};
use kcore::task::{self, TaskHandle};
use super::{Array, BlockDriver, SECTOR, BYTES};

const DEPTH: usize = 64;
pub(super) const MAX: usize = 64 * 1024;

pub(super) struct Worker {
    pending: IrqSpinLock<VecDeque<PinnedIo>>,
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
        *slot = task::spawn_with("raid-io", (array, page), run);
        if slot.is_some() {
            self.enabled.store(true, Ordering::Release);
            self.wake.signal();
        }
        slot.is_some()
    }

    pub fn enabled(&self) -> bool { self.enabled.load(Ordering::Acquire) }

    pub fn submit(&self, req: PinnedIo) -> Result<(), SubmitError> {
        let io = req.raw();
        match io.op {
            IO_FLUSH if io.count == 0 => (),
            IO_READ | IO_WRITE if io.count != 0 && io.count as usize <= MAX / SECTOR
                && io.phys % 4 == 0 && io.phys.checked_add(u64::from(io.count) * SECTOR as u64).is_some() => (),
            _ => return Err(SubmitError::Invalid),
        }
        let mut pending = self.pending.lock();
        if !self.enabled() { return Err(SubmitError::Unsupported); }
        if pending.len() == DEPTH { return Err(SubmitError::Busy); }
        pending.push_back(req);
        drop(pending);
        self.wake.signal();
        Ok(())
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

fn run((array, mut page): (&'static Array, DmaBuffer)) {
    let worker = &array.worker;
    // Admission starts only after the task has a handle. A stop before
    // the first timeslice must also wake this wait.
    worker.wake.wait();
    let mut budget = 0;
    loop {
        let req = {
            let mut pending = worker.pending.lock();
            if pending.is_empty() && !worker.enabled() { break; }
            pending.pop_front()
        };
        // Yield after each 64 KiB of background I/O. A foreground
        // request wakes us immediately, and is served before more copy.
        if worker.enabled() && array.background(&mut page) {
            budget += 1;
            if budget == 16 {
                budget = 0;
                if req.is_none() { worker.wake.wait_for(kcore::time::Duration::from_millis(1)); }
            }
        } else if req.is_none() {
            worker.wake.wait();
        }
        let Some(mut req) = req else { continue };
        let io = req.raw();
        let sector = io.sector;
        let fua = io.fua != 0;
        let data = &mut page.as_mut_slice()[..io.count as usize * SECTOR];
        let ok = match io.op {
            IO_FLUSH => array.flush(),
            IO_WRITE => req.copy(data) && array.write(sector, data, fua),
            IO_READ => array.read(sector, data) && req.copy(data),
            _ => false,
        };
        req.finish(ok);
    }
}
