//! ConnectX-6 Lx Ethernet, one or four queues per direction.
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
mod idle;
mod irq;
mod layout;
mod pci;
mod policy;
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
    notify: irq::Notify,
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
type Registered = (&'static Port, net::Nic);
static PORTS: Once<Vec<Option<Registered>>> = Once::new();
static PLAN: Once<policy::Plan> = Once::new();
static DEVICES: Once<Vec<PciDevice>> = Once::new();
static NODES: Once<Vec<Option<usize>>> = Once::new();
static PROBING: TryLock<Vec<Option<Registered>>> = TryLock::new(Vec::new());
static STATS: Once<kcore::cmd::Command> = Once::new();

fn poll_slot(slot: usize) {
    // Boot publishes the complete table before it enables scheduling.
    while !task::stopping() {
        if let Some(ports) = PORTS.get() {
            if let Some((port, _)) = ports[slot] {
                // Soft IRQs run on the raising CPU and serialize each lane.
                // Elect one poller per DMA node, including when its first
                // port has fewer queues than a later one.
                let data = !ports[..slot].iter().flatten().any(|(p, _)| p.rx_node == port.rx_node);
                if data && kcore::numa::node_count() > 1 {
                    let mask = kcore::numa::node_cpus(port.rx_node) & kcore::cpu::online_mask();
                    if !mask.is_empty() {
                        if let Some(worker) = task::spawn_on_with("mlx5/local", mask, port, poll_local) {
                            worker.detach();
                            for (peer, nic) in ports.iter().flatten() {
                                if peer.rx_node == port.rx_node { nic.use_local_poller(); }
                            }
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

fn poll_lane((port, mask, lane): (&'static Port, usize, usize)) {
    port.run_lane(lane, mask, true);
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
        let peers = PORTS.get().expect("published ports").iter().flatten()
            .filter(|(p, _)| p.rx_node == self.rx_node);
        let lanes = peers.clone().map(|(p, _)| p.lanes.max(p.tx_lanes)).max().unwrap_or(1);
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
            let bits = peers.clone().fold(0, |mask, (p, _)| mask | p.lane_mask(lane));
            if let Some(worker) = task::spawn_on_with(name, group, (self, bits, lane), poll_lane) {
                worker.detach();
            } else {
                alarm!("mlx5: shared poll for lane {lane}");
                fallback |= bits;
            }
        }
        fallback
    }

    fn poll(&'static self, data: bool) {
        let extra = if data { self.start_lanes() } else { 0 };
        let mask = if data {
            extra | (1 << softirq::TYPE_NET_RX) | (1 << softirq::TYPE_NET_TX)
        } else {
            extra
        };
        // A missing worker shares lane zero's periodic pass.
        self.run_lane(0, mask, extra == 0);
    }

    fn run_lane(&self, lane: usize, mask: usize, dedicated: bool) {
        let peers = PORTS.get().expect("published ports").iter().flatten()
            .filter(|(p, _)| p.rx_node == self.rx_node);
        let worker = &self.notify.workers[lane];
        let mut poll = idle::Poll::default();
        while !task::stopping() && !self.stopped.load(Ordering::Acquire) {
            let mut can_park = dedicated;
            if lane == 0 {
                if let Some(mut control) = self.control.try_lock() {
                    let Control { hca, pci, events } = &mut *control;
                    events.poll(hca, pci, Some(&self.notify));
                } else {
                    can_park = false;
                }
            }
            if mask == 0 {
                // A second function on this node only services its EQ.
                if can_park && self.notify.vector().is_some() {
                    worker.wait(true);
                } else {
                    task::sleep(Duration::from_millis(1));
                }
                continue;
            }

            let mut progress = 0u64;
            let mut pending = false;
            for (p, _) in peers.clone() {
                if lane >= p.lanes.max(p.tx_lanes) { continue; }
                can_park &= p.notify.enabled.load(Ordering::Acquire);
                let tx = &p.sent[lane];
                let posted = tx.frames.load(Ordering::Relaxed);
                pending |= posted != tx.completions.load(Ordering::Relaxed);
                let received = p.notify.rx.lanes[lane].frames.load(Ordering::Relaxed);
                progress = progress.wrapping_add(posted).wrapping_add(received);
            }
            let park = poll.parked(can_park, progress, pending);
            // Publish before the last pass. Its RX owner arms under the
            // queue lock and checks ownership again before going quiet.
            worker.parked.store(park, Ordering::Release);
            softirq::raise_mask(mask);
            worker.wait(park);
        }
    }

    fn quiesce(&self) {
        self.stopped.store(true, Ordering::Release);
        self.notify.stop();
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
            tx.flush_and_notify(queue, self);
        }
    }

    fn process_rx(&'static self, rx: &mut eth::Rx, queue: &mut net::RxQueue<'_>) {
        if !self.stopped.load(Ordering::Acquire) {
            rx.receive(queue, self);
        }
    }
}

/// Only host-owned functions participate in the budget. The driver
/// enumerates the same frozen PCI table again when it opens the ports.
pub fn prepare(rss: usize, tx: usize, rx: usize, cpus: usize, frames: usize) -> usize {
    let mut devices = Vec::new();
    let mut start = 0;
    while let Some((index, dev)) = kcore::pci::find_device_from(MELLANOX, MT2894, start) {
        devices.push(dev);
        start = index + 1;
    }
    let ports = devices.len();
    assert!(DEVICES.set(devices).is_ok());
    let plan = policy::Plan { rss, tx, rx, cpus, ports };
    assert!(PLAN.set(plan).is_ok());
    if ports == 0 { return frames; }
    let target = plan.pool(frames, kcore::system::memory().free_pages as usize);
    say!("mlx5: {ports} functions, auto CPUs {cpus}, frame request {target}");
    target
}

pub fn count() -> usize { DEVICES.get().map_or(0, Vec::len) }

pub fn discover(dsdt: &[u8]) {
    use kcore::{numa, pci};
    let Some(devices) = DEVICES.get() else { return };
    let mut nodes = Vec::new();
    if nodes.try_reserve_exact(devices.len()).is_err() { return; }
    for &dev in devices {
        let nearest = pci::root_port(dev).and_then(|(bus, adr)| {
            let domain = pci::proximity::domain(dsdt, bus, adr)?;
            let node = (0..numa::node_count()).find(|&n| numa::node_info(n)
                .is_some_and(|info| info.domain == u64::from(domain) && info.free_pages != 0))?;
            say!("mlx5: {:02x}:{:02x}.{} root bus {bus:02x} domain {domain} node {node}",
                 dev.bus, dev.slot, dev.func);
            Some(node)
        });
        nodes.push(nearest);
    }
    assert!(NODES.set(nodes).is_ok());
}

pub fn node(slot: usize) -> Option<usize> {
    NODES.get()?.get(slot).copied().flatten()
}

/// The BSP calls once per function, with that function's boot allocation
/// preference in effect for all DMA, queue backing and TCP reservations.
pub fn probe(slot: usize) {
    let dev = DEVICES.get().expect("mlx5 prepared")[slot];
    say!("mlx5: ConnectX-6 Lx at {:02x}:{:02x}.{}", dev.bus, dev.slot, dev.func);
    let pool = net::frame::POOL.stats();
    let q = PLAN.get().expect("mlx5 plan").queues(slot, pool.in_ring + pool.in_caches,
                                                  kcore::system::memory().free_pages as usize);
    let port = start::open(dev, slot, q.rss, q.tx, q.deep);
    if let Some((driver, nic)) = port {
        if q.tune { stats::autostart(driver, nic); }
    } else {
        alarm!("mlx5: initialization failed for {:02x}:{:02x}.{}", dev.bus, dev.slot, dev.func);
    }
    let mut ports = PROBING.try_lock().expect("boot probe");
    assert_eq!(slot, ports.len());
    ports.push(port);
}

pub fn finish() {
    let ports = core::mem::take(&mut *PROBING.try_lock().expect("boot probe"));
    let active = ports.iter().any(Option::is_some);
    assert!(PORTS.set(ports).is_ok());
    if active {
        let ports = PORTS.get().expect("published ports");
        for (port, _) in ports.iter().flatten() {
            let leader = ports.iter().flatten().find(|(p, _)| p.rx_node == port.rx_node)
                .expect("node includes this port").0;
            match port.notify.attach(port, leader) {
                Some(vector) => say!("mlx5: MSI-X vector {vector}, adaptive polling on node {}", port.rx_node),
                None => alarm!("mlx5: no completion interrupt, keeping periodic polling"),
            }
        }
        match kcore::cmd::Command::register("mlx5stat", "mlx5stat <index> [irq=on/off|profile=auto/off|rss=on/off/ports/source/service|depth=N|burst=...|txq=...|csum=...|tso=...]", stats::show) {
            Ok(cmd) => assert!(STATS.set(cmd).is_ok()),
            Err(_) => alarm!("mlx5: cannot register mlx5stat"),
        }
    }
}

pub fn shutdown() {
    if let Some(ports) = PORTS.get() {
        for (port, _) in ports.iter().flatten() {
            port.quiesce();
        }
    }
}
