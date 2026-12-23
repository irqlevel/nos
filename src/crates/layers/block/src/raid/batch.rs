//! Issue disjoint writes to both members, or distribute reads. One
//! completion ring identifies both the logical request and the member.
//! The mutex fences metadata changes, flushes, scrub and recovery until
//! every accepted command has completed or its DMA has been retired.
use super::{Array, State, port::DEADLINE_NS, worker::{Body, Request, WIDTH}};
use crate::queue::Window;
use kcore::block::{SubmitError, IO_FLUSH, IO_WRITE};
use kcore::dma::DmaBuffer;
use kcore::time::{boot_time_ns, Duration};
use kcore::{klog, task};

#[derive(Clone, Copy, Default)]
struct Legs {
    // One bit per physical role. A failed role is not issued more I/O.
    todo: u8,
    running: u8,
    done: u8,
}

impl State {
    fn active_mask(&self) -> u8 {
        self.drives.iter().enumerate().fold(0, |mask, (i, drive)| {
            mask | (u8::from(drive.as_ref().is_some_and(|d| d.active)) << i)
        })
    }

    fn limit(&self) -> usize {
        if self.failed || !self.writable || self.job.is_some() { return 0; }
        self.drives.iter().flatten().filter(|d| d.active).map(|d| {
            if d.port.online() && d.port.disk.can_submit() { d.port.limit() } else { 0 }
        }).min().unwrap_or(0)
    }

    /// Advance the same command(s) from kick, reap or the worker. Only
    /// the worker or a caller needing exclusive access may wait or fence.
    fn issue(&mut self, requests: &[Request], legs: &mut [Legs], window: &mut Window, run: &mut Run,
             wait: bool) -> bool {
        let write = requests[0].op == IO_WRITE;
        let mut failed = run.failed;
        loop {
            let mut kicked = 0;
            let mut blocked = 0;
            for (slot, leg) in legs.iter_mut().enumerate() {
                for role in 0..2 {
                    let bit = 1 << role;
                    if leg.todo & bit == 0 || (failed | blocked) & bit != 0 { continue; }
                    let drive = self.drives[role].as_ref().unwrap();
                    let req = &requests[slot];
                    let disk = drive.port.disk;
                    match window.issue(disk, role, slot, drive.record.offset + req.sector, req.len, write) {
                        Ok(()) => {
                            leg.todo &= !bit;
                            leg.running |= bit;
                            kicked |= bit;
                        }
                        Err(SubmitError::Busy) => blocked |= bit,
                        Err(_) => failed |= bit,
                    }
                }
            }
            for role in 0..2 {
                if (kicked | blocked) & (1 << role) != 0 {
                    self.drives[role].as_ref().unwrap().port.disk.kick();
                }
            }
            let mut progress = false;
            while let Some((slot, role, ok)) = window.reap() {
                let bit = 1 << role;
                legs[slot].running &= !bit;
                if ok { legs[slot].done |= bit; } else { failed |= bit; }
                progress = true;
            }
            let todo = legs.iter().fold(0, |mask, leg| mask | leg.todo) & !failed;
            run.failed = failed;
            if window.pending() == 0 && todo == 0 { return wait || failed == 0; }
            if !wait { return false; }
            let left = DEADLINE_NS.saturating_sub(boot_time_ns().saturating_sub(run.start));
            if left == 0 {
                let retired = legs.iter().fold(todo, |mask, leg| mask | leg.running);
                for role in 0..2 {
                    if retired & (1 << role) != 0 {
                        self.drives[role].as_mut().unwrap().port.expire();
                    }
                }
                run.failed |= retired;
                if window.pending() != 0 { window.quarantine(); }
                return true;
            }
            if progress { continue; }
            if window.pending() == 0 {
                task::sleep_ms(1);
            } else {
                // A full controller can free a slot for us without
                // signalling this ring. Retry it even if the other
                // member has stopped completing commands.
                let wait = if todo == 0 { left } else { left.min(1_000_000) };
                window.wait(Duration::from_nanos(wait));
            }
        }
    }

    fn fence(&mut self, failed: u8) -> bool {
        if failed == 0 { return true; }
        for role in 0..2 {
            if failed & (1 << role) != 0 {
                let drive = self.drives[role].as_mut().unwrap();
                drive.active = false;
                klog!(0, "raid1: {} batch I/O error, excluded", drive.port.disk.name());
            }
        }
        // A write is successful only after the remaining disk has also
        // persisted the exclusion. Never promote a partially written peer.
        if self.active() == 0 { return self.stop(); }
        self.persist(false)
    }
}

struct Run {
    start: u64,
    failed: u8,
}

impl Run {
    fn new() -> Self { Self { start: boot_time_ns(), failed: 0 } }
}

impl State {
    fn prepare(&mut self, requests: &mut [Request], legs: &mut [Legs], window: &mut Window) {
        let write = requests[0].op == IO_WRITE;
        let active = self.active_mask();
        for (i, request) in requests.iter_mut().enumerate() {
            match &mut request.body {
                Body::Loan(loan) => window.exchange(i, &mut loan.data, request.len),
                Body::Fixed(io) => {
                    if write && !io.copy(window.bytes(i, request.len)) { continue; }
                }
            }
            legs[i].todo = if write || active != 3 { active } else {
                let bit = 1 << self.next_read;
                self.next_read ^= 1;
                bit
            };
        }
    }

    fn complete(&mut self, requests: &mut [Request], legs: &[Legs], window: &mut Window,
                failed: u8, scratch: &mut DmaBuffer) {
        let write = requests[0].op == IO_WRITE;
        let fenced = self.fence(failed);
        let kept = self.active_mask();
        for (i, request) in requests.iter_mut().enumerate() {
            let leg = legs[i];
            if let Body::Loan(loan) = &mut request.body {
                window.exchange(i, &mut loan.data, request.len);
            }
            if !fenced || self.failed { continue; }
            if write {
                request.ok = leg.done & kept == kept;
                continue;
            }

            // A timed-out read can still DMA to its old page. Read the
            // survivor into a fresh buffer, never over the late command.
            let (data, fixed) = match &mut request.body {
                Body::Loan(loan) => (&mut loan.data.as_mut_slice()[..request.len], None),
                Body::Fixed(io) if leg.running != 0 => (&mut scratch.as_mut_slice()[..request.len], Some(io)),
                Body::Fixed(io) => (window.bytes(i, request.len), Some(io)),
            };
            if leg.done & kept == 0 && !self.mirror(true, |d| {
                d.port.read(d.record.offset + request.sector, data)
            }) { continue; }
            request.ok = fixed.is_none_or(|io| io.copy(data));
        }
    }
}

impl Array {
    pub(super) fn transfer_batch(&self, requests: &mut [Request], pool: &mut Option<Window>,
                                scratch: &mut DmaBuffer) -> bool {
        let Some(window) = pool.as_mut() else { return false };
        if requests[0].op == IO_FLUSH || requests[0].fua { return false; }
        let mut state = self.state.lock();
        if state.limit() < requests.iter().map(|r| r.len).max().unwrap_or(0) { return false; }
        if requests[0].op == IO_WRITE && !state.dirty && !state.persist(false) { return true; }
        let mut legs = [Legs::default(); WIDTH];
        let legs = &mut legs[..requests.len()];
        state.prepare(requests, legs, window);
        let mut run = Run::new();
        state.issue(requests, legs, window, &mut run, true);
        state.complete(requests, legs, window, run.failed, scratch);
        if window.pending() != 0 { *pool = None; }
        true
    }
}

mod single;
pub(super) use single::Serialized;
