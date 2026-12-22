//! An MSI-X entry per function. Only its task touches the EQ. A receive
//! completion wakes the existing poller for that lane on the DMA node.
use alloc::sync::Arc;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering::{Acquire, Release, Relaxed}};
use kcore::{msix::{MsixInterrupt, MsixTable}, once::Once, sync::Event, task, time::Duration};
use crate::{eth::Rx, idle::Arm, layout::rss::LANES, stats::RxStats, Port, POLL};

/// Continue to drain the EQ and check the rings even if an interrupt is
/// lost. This also covers a worker which could not take the control lock.
const WATCH: Duration = Duration::from_millis(10);

struct Vector {
    // Drop the callback before its table on setup failure.
    handler: MsixInterrupt,
    table: MsixTable,
}

pub struct Lane {
    event: Option<Event>,
    pub parked: AtomicBool,
    pub sleeps: AtomicU64,
}

impl Lane {
    fn new() -> Self {
        Self { event: Event::new(), parked: AtomicBool::new(false), sleeps: AtomicU64::new(0) }
    }

    fn signal(&self) {
        if let Some(e) = &self.event { e.signal(); }
    }

    pub fn wait(&self, park: bool) {
        if park {
            if let Some(e) = &self.event {
                self.sleeps.fetch_add(1, Relaxed);
                e.wait_for(WATCH);
                return;
            }
        }
        task::sleep(POLL);
    }
}

pub struct Notify {
    vector: Once<Vector>,
    pub enabled: AtomicBool,
    pub interrupts: AtomicU64,
    pub completions: AtomicU64,
    pub arms: AtomicU64,
    pub eq_pending: AtomicBool,
    pub rx: Arc<RxStats>,
    pub arm: [Arm; LANES],
    numbers: [Option<u32>; LANES],
    // Each function has a control waiter (index zero). Data workers
    // are shared and wait on the first function on the same node.
    pub workers: [Lane; LANES],
    group: Once<&'static [Lane; LANES]>,
}

impl Notify {
    pub fn new(rx: &[Rx], stats: &Arc<RxStats>) -> Self {
        Self {
            vector: Once::new(),
            enabled: AtomicBool::new(false),
            interrupts: AtomicU64::new(0),
            completions: AtomicU64::new(0),
            arms: AtomicU64::new(0),
            eq_pending: AtomicBool::new(true),
            rx: stats.clone(),
            arm: Default::default(),
            numbers: core::array::from_fn(|i| rx.get(i).map(Rx::cq_number)),
            workers: core::array::from_fn(|_| Lane::new()),
            group: Once::new(),
        }
    }

    pub fn attach(&'static self, port: &'static Port, leader: &'static Port) -> Option<u8> {
        let lanes = &leader.notify.workers;
        self.group.set(lanes).ok()?;
        if self.workers[0].event.is_none() || lanes.iter().any(|l| l.event.is_none()) {
            return None;
        }
        let table = MsixTable::new(&port.dev)?;
        if !table.is_ready() || table.table_size() == 0 { return None; }
        // CREATE_EQ selects entry zero. The EQ remains fired until the
        // poller is running. The IRQ itself never takes the control lock.
        let handler = MsixInterrupt::register_for(&table, 0, port, interrupt)?;
        let vector = handler.vector();
        self.vector.set(Vector { handler, table }).ok()?;
        self.enabled.store(true, Release);
        Some(vector)
    }

    pub fn vector(&self) -> Option<u8> {
        self.vector.get().map(|v| v.handler.vector())
    }

    pub fn stop(&self) {
        self.enabled.store(false, Release);
        if let Some(v) = self.vector.get() { v.table.mask(0); }
    }

    pub fn lane(&self, lane: usize) -> &Lane {
        &self.group.get().copied().unwrap_or(&self.workers)[lane]
    }

    pub fn complete(&self, number: u32) {
        if let Some(i) = self.numbers.iter().position(|&n| n == Some(number)) {
            if self.arm[i].fired() {
                self.completions.fetch_add(1, Relaxed);
                self.lane(i).signal();
            }
        }
    }

    // A cold send must not wait for an RX interrupt to retire its last
    // descriptor. A signal racing wait_for is retained by Event.
    pub fn posted(&self, lane: usize) {
        let worker = self.lane(lane);
        if worker.parked.load(Acquire) { worker.signal(); }
    }
}

fn interrupt(port: &'static Port) {
    if port.stopped.load(Acquire) { return; }
    let irq = &port.notify;
    irq.interrupts.fetch_add(1, Relaxed);
    irq.eq_pending.store(true, Release);
    irq.workers[0].signal();
}
