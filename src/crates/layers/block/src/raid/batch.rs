//! A mirror holds one DMA allocation per live logical request. Each
//! physical tag names a slot and a role. Slots retire independently, but
//! a change of direction, overlapping writes or a flush require a drain.
use alloc::vec::Vec;
use super::{State, port::DEADLINE_NS, worker::{Body, Request, MAX, WIDTH}, BYTES};
use crate::queue::Window;
use kcore::block::{SubmitError, IO_FLUSH, IO_WRITE};
use kcore::dma::DmaBuffer;
use kcore::time::{boot_time_ns, Duration};
use kcore::{klog, task};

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

// One bit per slot. The worker also uses this pool when the caller
// cannot drive the requests itself.
const SLOTS: usize = u32::BITS as usize;
const _: () = assert!(WIDTH <= SLOTS);

fn indices(mut mask: u32) -> impl Iterator<Item = usize> + Clone {
    core::iter::from_fn(move || {
        if mask == 0 { return None; }
        let i = mask.trailing_zeros();
        mask &= mask - 1;
        Some(i as usize)
    })
}

struct Flight {
    req: Request,
    start: u64,
    // One bit per member. Only successfully submitted commands run.
    todo: u8,
    running: u8,
    done: u8,
}

struct Pipeline {
    window: Window,
    scratch: DmaBuffer,
    slots: Vec<Option<Flight>>,
    live: u32,
    submit: u32,
    ready: u32,
    // Outstanding commands per role, including staged submissions.
    load: [usize; 2],
    failed: u8,
    drained: bool,
}

impl Pipeline {
    fn new() -> Option<Self> {
        let mut slots = Vec::new();
        slots.try_reserve_exact(SLOTS).ok()?;
        slots.resize_with(SLOTS, || None);
        Some(Self { window: Window::new(SLOTS, MAX)?, scratch: DmaBuffer::new(MAX / BYTES)?,
            slots, live: 0, submit: 0, ready: 0, load: [0; 2], failed: 0, drained: false })
    }

    fn accepts(&self, req: &Request, max: usize, dirty: bool) -> bool {
        self.live != u32::MAX && !self.drained && self.failed == 0
            && req.len <= max && !req.fua && req.op != IO_FLUSH && (req.op != IO_WRITE || dirty)
            && req.joins(indices(self.live).map(|i| &self.slots[i].as_ref().unwrap().req))
    }

    fn stage(&mut self, state: &mut State, mut req: Request, start: u64) {
        let slot = self.live.trailing_ones() as usize;
        let bit = 1 << slot;
        let write = req.op == IO_WRITE;
        let mut todo = state.active_mask();
        match &mut req.body {
            Body::Loan(loan) => self.window.exchange(slot, &mut loan.data, req.len),
            Body::Fixed(io) => {
                if write && !io.copy(self.window.bytes(slot, req.len)) { todo = 0; }
            }
        }
        if !write && todo == 3 {
            let role = match self.load[0].cmp(&self.load[1]) {
                core::cmp::Ordering::Less => 0,
                core::cmp::Ordering::Greater => 1,
                core::cmp::Ordering::Equal => state.next_read,
            };
            state.next_read = 1 - role;
            todo = 1 << role;
        }
        for role in 0..2 {
            self.load[role] += usize::from(todo & (1 << role) != 0);
        }
        self.slots[slot] = Some(Flight { req, start, todo, running: 0, done: 0 });
        self.live |= bit;
        if todo == 0 { self.ready |= bit; } else { self.submit |= bit; }
    }

    // A busy member must not prevent dispatch to the other. Retry after
    // the next completion, without duplicating any accepted command.
    fn issue(&mut self, state: &State) {
        let mut kicked = 0;
        let mut blocked = 0;
        for slot in indices(self.submit) {
            let f = self.slots[slot].as_mut().unwrap();
            for role in 0..2 {
                let bit = 1 << role;
                if f.todo & bit == 0 || (self.failed | blocked) & bit != 0 { continue; }
                let drive = state.drives[role].as_ref().unwrap();
                let sector = drive.record.offset + f.req.sector;
                match self.window.issue(drive.port.disk, role, slot, sector, f.req.len, f.req.op == IO_WRITE) {
                    Ok(()) => {
                        f.todo &= !bit;
                        f.running |= bit;
                        kicked |= bit;
                    }
                    Err(SubmitError::Busy) => blocked |= bit,
                    Err(_) => self.failed |= bit,
                }
            }
            if f.todo == 0 { self.submit &= !(1 << slot); }
        }
        for role in 0..2 {
            if (kicked | blocked) & (1 << role) != 0 {
                state.drives[role].as_ref().unwrap().port.disk.kick();
            }
        }
    }

    fn reap(&mut self) -> bool {
        let mut progress = false;
        while let Some((slot, role, ok)) = self.window.reap() {
            let f = self.slots[slot].as_mut().unwrap();
            let bit = 1 << role;
            f.running &= !bit;
            self.load[role] -= 1;
            if ok { f.done |= bit; } else { self.failed |= bit; }
            if f.running | f.todo == 0 { self.ready |= 1 << slot; }
            progress = true;
        }
        progress
    }

    // Only the exclusive path can wait, retire DMA or persist an
    // exclusion. Bound each command by its own admission time, even
    // while other slots are turning over. A timeout on one member must
    // not retire newer I/O on the other.
    fn drain(&mut self, state: &mut State) {
        if self.drained { return; }
        let mut retired = 0;
        loop {
            let progress = self.reap();
            let now = boot_time_ns();
            let mut left = DEADLINE_NS;
            let mut pending = 0;
            for slot in indices(self.live & !self.ready) {
                let f = self.slots[slot].as_ref().unwrap();
                let roles = (f.running & !retired) | (f.todo & !self.failed);
                if roles == 0 { continue; }
                let remaining = DEADLINE_NS.saturating_sub(now.saturating_sub(f.start));
                if remaining == 0 {
                    for role in 0..2 {
                        if roles & (1 << role) != 0 {
                            state.drives[role].as_mut().unwrap().port.expire();
                        }
                    }
                    retired |= roles;
                    self.failed |= roles;
                } else {
                    pending |= roles;
                    left = left.min(remaining);
                }
            }
            if pending & !retired == 0 { break; }
            if self.submit != 0 {
                self.issue(state);
                if self.reap() || progress { continue; }
                left = left.min(1_000_000);
            }
            if self.window.pending() == 0 { task::sleep_ms(1); }
            else { self.window.wait(Duration::from_nanos(left)); }
        }
        if self.window.pending() != 0 { self.window.quarantine(); }
        state.fence(self.failed);
        self.ready = self.live;
        self.drained = true;
    }

    // A normal completion touches only its own slot. A failure first
    // drains the whole window and fences all lost members.
    fn take(&mut self, state: &mut State) -> Request {
        let slot = self.ready.trailing_zeros() as usize;
        let mut f = self.slots[slot].take().unwrap();
        self.live &= !(1 << slot);
        self.ready &= !(1 << slot);
        if self.live == 0 {
            self.submit = 0;
            self.failed = 0;
            self.load = [0; 2];
            self.drained = false;
        }
        let req = &mut f.req;
        if let Body::Loan(loan) = &mut req.body {
            self.window.exchange(slot, &mut loan.data, req.len);
        }
        let kept = state.active_mask();
        if state.failed || kept == 0 { return f.req; }
        if req.op == IO_WRITE {
            req.ok = f.done & kept == kept;
            return f.req;
        }

        // A retired read can still DMA to its old page. Read the
        // survivor into a fresh buffer, never over the late command.
        let (data, fixed) = match &mut req.body {
            Body::Loan(loan) => (&mut loan.data.as_mut_slice()[..req.len], None),
            Body::Fixed(io) if f.running != 0 => (&mut self.scratch.as_mut_slice()[..req.len], Some(io)),
            Body::Fixed(io) => (self.window.bytes(slot, req.len), Some(io)),
        };
        let ok = f.done & kept != 0 || state.mirror(true, |d| {
            d.port.read(d.record.offset + req.sector, data)
        });
        req.ok = ok && fixed.is_none_or(|io| io.copy(data));
        f.req
    }
}

mod direct;
pub(super) use direct::Serialized;
