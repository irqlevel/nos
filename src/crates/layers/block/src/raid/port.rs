//! A member's private DMA buffer. After a deadline the device may still
//! complete, so its pages and completion slot must never be reassigned.
use core::sync::atomic::{AtomicU64, Ordering};
use kcore::block::SubmitError;
use kcore::time::{boot_time_ns, Duration};
use kcore::{klog, task};
use crate::{Disk, queue::Queue};
use super::Result;

pub(super) const DEADLINE_NS: u64 = 10_000_000_000;
static RETIRED: AtomicU64 = AtomicU64::new(0);
const _: () = assert!(crate::table::MAX_DEVICES < 64);

pub(crate) struct Port {
    pub disk: Disk,
    queue: Option<Queue>,
    started: u64,
}

impl Port {
    fn bit(disk: Disk) -> u64 {
        1 << disk.parent().unwrap_or(disk).handle()
    }

    pub fn new(disk: Disk) -> Result<Self> {
        if RETIRED.load(Ordering::Acquire) & Self::bit(disk) != 0 {
            return Err("member retired after timeout");
        }
        let queue = if disk.can_submit() {
            let q = Queue::new(Some(disk), 1, 1, None).ok_or("no member queue")?;
            if q.asynchronous().is_none() { return Err("member queue cannot transfer a page"); }
            Some(q)
        } else { None };
        Ok(Self { disk, queue, started: 0 })
    }

    // Keep probes small. Once selected, the member can also take
    // ordinary reads and writes larger than a page in one command.
    pub(super) fn widen(&mut self) {
        if self.queue.is_none() { return; }
        let pages = self.disk.submit_max().min(super::worker::MAX) / mdraid::BYTES;
        if pages > 1 {
            if let Some(q) = Queue::new(Some(self.disk), 1, pages, None) {
                if q.asynchronous().is_some() { self.queue = Some(q); }
            }
        }
    }

    pub(super) fn limit(&self) -> usize {
        self.queue.as_ref().map_or(mdraid::BYTES, |q| {
            q.buffer_len().min(q.asynchronous().unwrap_or(mdraid::BYTES))
        })
    }

    pub(super) fn expire(&mut self) -> bool {
        RETIRED.fetch_or(Self::bit(self.disk), Ordering::AcqRel);
        if let Some(q) = self.queue.take() { q.quarantine(); }
        klog!(0, "raid: {} timed out, controller I/O quarantined", self.disk.name());
        false
    }

    fn start(&mut self, sector: u64, len: usize, write: bool) -> bool {
        self.started = boot_time_ns();
        let Some(q) = self.queue.as_mut() else { return false };
        loop {
            let result = if len == 0 { q.start_flush(0) } else { q.start(0, 0, len, sector, write) };
            match result {
                Ok(()) => { q.kick(); return true; }
                Err(SubmitError::Busy) => {
                    if boot_time_ns().saturating_sub(self.started) >= DEADLINE_NS { return self.expire(); }
                    q.kick();
                    task::sleep_ms(1);
                }
                // Cacheless virtio or a controller with a synchronous flush.
                Err(SubmitError::Unsupported) if len == 0 => return self.disk.flush().is_ok(),
                Err(_) => return false,
            }
        }
    }

    fn wait(&mut self) -> bool {
        let Some(q) = self.queue.as_mut() else { return self.online() };
        if q.in_flight() == 0 { return true; }
        loop {
            if let Some((_, ok)) = q.reap() { return ok; }
            let left = DEADLINE_NS.saturating_sub(boot_time_ns().saturating_sub(self.started));
            if left == 0 { return self.expire(); }
            q.wait(Duration::from_nanos(left));
        }
    }

    pub(super) fn online(&self) -> bool {
        RETIRED.load(Ordering::Acquire) & Self::bit(self.disk) == 0
    }

    pub fn read(&mut self, sector: u64, out: &mut [u8]) -> bool {
        if !self.online() { return false; }
        if self.queue.is_none() { return self.disk.read(sector, out).is_ok(); }
        if out.len() > self.limit() { return false; }
        if !self.start(sector, out.len(), false) || !self.wait() { return false; }
        let Some(bytes) = self.queue.as_mut().and_then(|q| q.bytes(0)) else { return false };
        out.copy_from_slice(&bytes[..out.len()]);
        true
    }

    pub fn begin(&mut self, sector: u64, data: &[u8], fua: bool) -> bool {
        if !self.online() { return false; }
        let Some(q) = self.queue.as_mut() else { return self.disk.write(sector, data, fua).is_ok() };
        let Some(buf) = q.bytes(0).and_then(|b| b.get_mut(..data.len())) else { return false };
        buf.copy_from_slice(data);
        self.start(sector, data.len(), true)
    }

    pub fn finish(&mut self, fua: bool) -> bool {
        self.wait() && (!fua || self.queue.is_none() || self.flush())
    }

    pub fn write(&mut self, sector: u64, data: &[u8], fua: bool) -> bool {
        self.begin(sector, data, fua) && self.finish(fua)
    }

    pub fn flush(&mut self) -> bool {
        if !self.online() { return false; }
        if self.queue.is_none() { return self.disk.flush().is_ok(); }
        self.start(0, 0, false) && self.wait()
    }
}
