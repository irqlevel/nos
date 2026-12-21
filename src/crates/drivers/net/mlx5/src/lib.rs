//! ConnectX-6 Lx Ethernet, one or four polled queues per direction.
//! Command layouts and device setup adapted from stormnic-mlx5 e532a3a.
//! See LICENSE and NOTICE here for its MIT terms and PRM references.
//! Section numbers and spec paths in this crate refer to that revision.
#![no_std]

extern crate alloc;

use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, Ordering};
use kcore::{once::Once, pci::PciDevice, softirq, sync::TryLock, task, time::Duration};

macro_rules! say {
    ($($arg:tt)*) => { kcore::klog!(0, $($arg)*) };
}
macro_rules! alarm {
    ($($arg:tt)*) => { kcore::klog!(0, $($arg)*) };
}
macro_rules! trace {
    ($($arg:tt)*) => { kcore::klog!(1, $($arg)*) };
}

mod cmd;
mod cmderr;
mod dma;
mod eth;
mod hca;
mod layout;
mod pci;
mod start;
mod stats;

const MELLANOX: u16 = 0x15b3;
const MT2894: u16 = 0x101f;
const POLL: Duration = Duration::from_nanos(125_000);

fn stall(d: core::time::Duration) {
    kcore::time::delay_us(d.as_micros().min(u128::from(u64::MAX)) as u64);
}

// Firmware requests can need allocations and synchronous commands. Keep
// them on a task, separate from both data rings and the stack's TX lock.
struct Control {
    hca: hca::Hca,
    pci: pci::PciIo,
    events: eth::Events,
}

struct Port {
    control: TryLock<Control>,
    lanes: usize,
    tx_lanes: usize,
    spread: AtomicBool,
    sent: [stats::Send; net::device::TX_LANES],
    rx_node: usize,
    tso: core::sync::atomic::AtomicUsize,
    bulk: core::sync::atomic::AtomicUsize,
    tx_checksum: AtomicBool,
    rx_checksum: AtomicBool,
    tx_offloaded: core::sync::atomic::AtomicUsize,
    rx_verified: core::sync::atomic::AtomicUsize,
    dev: PciDevice,
    stopped: AtomicBool,
}

// A slot per probed function. A refused registration never aliases the next
// function's poller, even if it is given the same ethN name.
static PORTS: Once<Vec<Option<&'static Port>>> = Once::new();
static STATS: Once<kcore::cmd::Command> = Once::new();

fn poll_slot(slot: usize) {
    // Boot publishes the complete table before it enables scheduling.
    while !task::stopping() {
        if let Some(ports) = PORTS.get() {
            if let Some(port) = ports[slot] {
                // Only one task raises the lane shared by every port. At
                // probe time only the BSP can run a worker. Now that the
                // scheduler is running we can hand it to the queue's node.
                let data = ports.iter().position(Option::is_some) == Some(slot);
                if data && kcore::numa::node_count() > 1
                    && ports.iter().flatten().all(|p| p.rx_node == port.rx_node)
                {
                    let mask = kcore::numa::node_cpus(port.rx_node) & kcore::cpu::online_mask();
                    if !mask.is_empty() {
                        if let Some(worker) = task::spawn_on_with("mlx5/local", mask, port, poll_local) {
                            worker.detach();
                            say!("mlx5: shared poll on node {} ({} CPUs)", port.rx_node, mask.count_ones());
                            return;
                        }
                        alarm!("mlx5: no local worker, retaining original poller");
                    }
                }
                port.poll(data);
            }
            return;
        }
        task::sleep(POLL);
    }
}

fn poll_local(port: &'static Port) {
    port.poll(true);
}

fn poll_lane((port, lane): (&'static Port, usize)) {
    while !task::stopping() && !port.stopped.load(Ordering::Acquire) {
        softirq::raise_mask(port.lane_mask(lane));
        task::sleep(POLL);
    }
}

impl Port {
    // A final SQ completion still needs a poll when no sender returns,
    // including after steering has switched back to the first queue.
    fn lane_mask(&self, lane: usize) -> usize {
        let mut mask = 0;
        if lane < self.lanes { mask |= 1 << net::device::RX_TYPES[lane]; }
        if lane < self.tx_lanes { mask |= 1 << net::device::TX_TYPES[lane]; }
        mask
    }

    // Prefer separate cache domains on the DMA node. Keep polling a
    // missing worker's lane here, so no queue can be left unserviced.
    fn start_lanes(&'static self) -> usize {
        let lanes = self.lanes.max(self.tx_lanes);
        if lanes == 1 {
            return 0;
        }
        let local = kcore::numa::node_cpus(self.rx_node) & kcore::cpu::online_mask();
        let mut unused = local;
        let mut fallback = 0;
        for lane in 0..lanes {
            let group = unused.iter().next().map(|cpu| {
                let peers = kcore::cpu::peers(cpu);
                if peers.l3.is_empty() { peers.threads } else { peers.l3 }
            }).unwrap_or(local) & local;
            unused &= !group;
            if lane == 0 {
                continue;
            }
            let name = ["", "mlx5/rss1", "mlx5/rss2", "mlx5/rss3"][lane];
            if let Some(worker) = task::spawn_on_with(name, group, (self, lane), poll_lane) {
                worker.detach();
            } else {
                alarm!("mlx5: shared poll for lane {lane}");
                fallback |= self.lane_mask(lane);
            }
        }
        fallback
    }

    fn poll(&'static self, data: bool) {
        let extra = self.start_lanes();
        let mask = if data {
            extra | (1 << softirq::TYPE_NET_RX) | (1 << softirq::TYPE_NET_TX)
        } else {
            extra
        };
        while !task::stopping() && !self.stopped.load(Ordering::Acquire) {
            if mask != 0 {
                softirq::raise_mask(mask);
            }
            if let Some(mut control) = self.control.try_lock() {
                let Control { hca, pci, events } = &mut *control;
                events.poll(hca, pci);
            }
            task::sleep(if mask != 0 { POLL } else { Duration::from_millis(1) });
        }
    }

    fn quiesce(&self) {
        self.stopped.store(true, Ordering::Release);
        if let Some(mut control) = self.control.try_lock() {
            let Control { hca, pci, .. } = &mut *control;
            hca::quiesce(hca, pci);
        } else {
            // At final shutdown an AP can have stopped in a firmware call.
            // Never wait on it and never release its DMA memory.
            alarm!("mlx5: control task busy at shutdown, stopping PCI bus master");
            pci::stop_dma(&self.dev);
        }
    }
}

impl net::NetDriver for Port {
    fn recycles_rx(&self) -> bool { true }

    fn receive_node(&self) -> Option<usize> {
        Some(self.rx_node)
    }

    fn tx_spread(&'static self) -> Option<&'static AtomicBool> {
        (self.tx_lanes > 1).then_some(&self.spread)
    }

    fn tcp_tx_checksum(&'static self) -> Option<&'static AtomicBool> {
        Some(&self.tx_checksum)
    }

    fn tcp_bulk(&'static self) -> Option<&'static core::sync::atomic::AtomicUsize> {
        Some(&self.bulk)
    }

    type Tx = eth::Tx;
    type Rx = eth::Rx;

    fn flush_tx(&'static self, tx: &mut eth::Tx, queue: &mut net::TxQueue<'_>) {
        if !self.stopped.load(Ordering::Acquire) {
            tx.flush(queue, self);
        }
    }

    fn process_rx(&'static self, rx: &mut eth::Rx, queue: &mut net::RxQueue<'_>) {
        if !self.stopped.load(Ordering::Acquire) {
            rx.receive(queue, self);
        }
    }
}

pub fn init(rss_slot: usize, tx_slot: usize, rx_slot: usize) {
    let mut ports = Vec::new();
    let mut start = 0;
    while let Some((index, dev)) = kcore::pci::find_device_from(MELLANOX, MT2894, start) {
        start = index + 1;
        say!("mlx5: ConnectX-6 Lx at {:02x}:{:02x}.{}", dev.bus, dev.slot, dev.func);
        let port = start::open(dev, ports.len(), ports.len() == rss_slot, ports.len() == tx_slot, ports.len() == rx_slot);
        ports.push(port);
        if port.is_none() {
            alarm!("mlx5: initialization failed for {:02x}:{:02x}.{}", dev.bus, dev.slot, dev.func);
        }
    }
    let active = ports.iter().any(Option::is_some);
    assert!(PORTS.set(ports).is_ok());
    if active {
        match kcore::cmd::Command::register("mlx5stat", "mlx5stat <index> [rss=on/off/ports/source/service|depth=N|burst=...|txq=...|csum=...|tso=...]", stats::show) {
            Ok(cmd) => assert!(STATS.set(cmd).is_ok()),
            Err(_) => alarm!("mlx5: cannot register mlx5stat"),
        }
    }
}

pub fn shutdown() {
    if let Some(ports) = PORTS.get() {
        for port in ports.iter().flatten() {
            port.quiesce();
        }
    }
}
