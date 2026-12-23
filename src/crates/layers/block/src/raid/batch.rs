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

    fn issue(&mut self, requests: &[Request], legs: &mut [Legs], window: &mut Window, write: bool) -> u8 {
        let start = boot_time_ns();
        let mut failed = 0u8;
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
            if window.pending() == 0 && todo == 0 { break; }
            let left = DEADLINE_NS.saturating_sub(boot_time_ns().saturating_sub(start));
            if left == 0 {
                let retired = legs.iter().fold(todo, |mask, leg| mask | leg.running);
                for role in 0..2 {
                    if retired & (1 << role) != 0 {
                        self.drives[role].as_mut().unwrap().port.expire();
                    }
                }
                failed |= retired;
                if window.pending() != 0 { window.quarantine(); }
                break;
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
        failed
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

impl Array {
    /// False means no request was consumed and the caller should use
    /// the ordinary path. Once anything is issued we finish the whole group.
    pub(super) fn transfer_batch(&self, requests: &mut [Request], pool: &mut Option<Window>,
                                scratch: &mut DmaBuffer) -> bool {
        let Some(window) = pool.as_mut() else { return false };
        if requests[0].op == IO_FLUSH || requests[0].fua { return false; }
        let write = requests[0].op == IO_WRITE;
        let mut state = self.state.lock();
        if state.failed || !state.writable || state.job.is_some() { return false; }
        let max = requests.iter().map(|r| r.len).max().unwrap_or(0);
        if state.drives.iter().flatten().filter(|d| d.active).any(|d| {
            !d.port.online() || !d.port.disk.can_submit() || d.port.limit() < max
        }) { return false; }

        if write && !state.dirty && !state.persist(false) { return true; }
        let active = state.active_mask();
        if active == 0 { return true; }
        let mut legs = [Legs::default(); WIDTH];
        let legs = &mut legs[..requests.len()];
        for (i, request) in requests.iter_mut().enumerate() {
            match &mut request.body {
                Body::Loan(loan) => window.exchange(i, &mut loan.data, request.len),
                Body::Fixed(io) => {
                    if write && !io.copy(window.bytes(i, request.len)) { continue; }
                }
            }
            legs[i].todo = if write || active != 3 { active } else {
                let bit = 1 << state.next_read;
                state.next_read ^= 1;
                bit
            };
        }

        let failed = state.issue(requests, legs, window, write);
        let fenced = state.fence(failed);
        let kept = state.active_mask();
        for (i, request) in requests.iter_mut().enumerate() {
            let leg = legs[i];
            if let Body::Loan(loan) = &mut request.body {
                window.exchange(i, &mut loan.data, request.len);
            }
            if !fenced || state.failed { continue; }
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
            if leg.done & kept == 0 && !state.mirror(true, |d| {
                d.port.read(d.record.offset + request.sector, data)
            }) { continue; }
            request.ok = fixed.is_none_or(|io| io.copy(data));
        }
        if window.pending() != 0 { *pool = None; }
        true
    }
}
