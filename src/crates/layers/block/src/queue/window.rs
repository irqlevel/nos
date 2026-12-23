//! One completion queue for a bounded set of two-way transfers. Both
//! write commands may read the same allocation. A read has one writer.
//! A buffer can change hands once both tags for its own slot are clear.
use super::{Disk, DmaBuffer, Queue, SubmitError, IN_FLIGHT_MAX, PAGE_SIZE};
use kcore::time::Duration;

pub(crate) struct Window {
    q: Queue,
    writing: bool,
}

impl Window {
    pub fn new(width: usize, bytes: usize) -> Option<Self> {
        if width == 0 || width > IN_FLIGHT_MAX / 2 || bytes == 0 || bytes % PAGE_SIZE != 0 {
            return None;
        }
        let mut q = Queue::new(None, width, bytes / PAGE_SIZE, None)?;
        q.busy.try_reserve_exact(width).ok()?;
        q.busy.resize(2 * width, 0);
        Some(Self { q, writing: false })
    }

    pub fn bytes(&mut self, slot: usize, len: usize) -> &mut [u8] {
        assert!(self.q.busy[2 * slot] | self.q.busy[2 * slot + 1] == 0);
        &mut self.q.bufs[slot].as_mut().unwrap().as_mut_slice()[..len]
    }

    /// Take a loan or return it. If the device still holds it, keep
    /// that allocation pinned and give the caller the slot's spare.
    pub fn exchange(&mut self, slot: usize, buffer: &mut DmaBuffer, len: usize) {
        let q = &mut self.q;
        let page = q.bufs[slot].as_mut().unwrap();
        if q.busy[2 * slot] | q.busy[2 * slot + 1] == 0 {
            core::mem::swap(page, buffer);
        } else {
            assert!(q.quarantined);
            // DMA for a write only reads these bytes. For a read the
            // original allocation must never be touched, even on error.
            let dst = &mut buffer.as_mut_slice()[..len];
            if self.writing { dst.copy_from_slice(&page.as_slice()[..len]); }
            else { dst.fill(0); }
        }
    }

    pub fn issue(&mut self, disk: Disk, role: usize, slot: usize, sector: u64, len: usize, write: bool)
        -> Result<(), SubmitError>
    {
        let q = &mut self.q;
        let Some(Some(page)) = q.bufs.get(slot) else { return Err(SubmitError::Invalid) };
        let ss = disk.sector_size() as usize;
        if q.quarantined || role >= 2 || ss == 0 || len == 0 || len % ss != 0
            || len > page.len() || len > disk.submit_max() {
            return Err(SubmitError::Invalid);
        }
        let tag = 2 * slot + role;
        if (q.in_flight != 0 && self.writing != write) || q.busy[tag] != 0
            || (!write && q.busy[tag ^ 1] != 0) {
            return Err(SubmitError::Invalid);
        }
        let count = u32::try_from(len / ss).map_err(|_| SubmitError::Invalid)?;
        self.writing = write;
        q.post(disk, tag, sector, count, write, (slot, 0))
    }

    pub fn reap(&mut self) -> Option<(usize, usize, bool)> {
        self.q.reap().map(|(tag, ok)| (tag / 2, tag % 2, ok))
    }

    /// Wake the logical queue on every physical completion. A wake is
    /// only a reason to reap. The logical request may still be pending.
    pub fn relay(&mut self, entry: Option<usize>) {
        assert!(entry.is_none_or(|e| e < super::QUEUES) && self.pending() == 0);
        self.q.relay = entry;
    }

    pub fn wait(&self, timeout: Duration) { self.q.wait(timeout); }

    pub fn pending(&self) -> usize { self.q.in_flight }

    pub fn quarantine(&mut self) {
        self.q.quarantined = true;
    }
}

impl Drop for Window {
    fn drop(&mut self) {
        if !self.q.quarantined { return; }
        // Only slots still owned by the controller must remain pinned.
        for (i, page) in self.q.bufs.iter_mut().enumerate() {
            if self.q.busy[2 * i] | self.q.busy[2 * i + 1] == 0 {
                *page = None;
            }
        }
    }
}
