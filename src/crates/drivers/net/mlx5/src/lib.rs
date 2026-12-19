//! ConnectX-6 Lx Ethernet, one polled queue pair per physical function.
//! Command layouts and device setup adapted from stormnic-mlx5 e532a3a.
//! See LICENSE and NOTICE here for its MIT terms and PRM references.
//! Section numbers and spec paths in this crate refer to that revision.
#![no_std]

extern crate alloc;

use alloc::boxed::Box;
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

const MELLANOX: u16 = 0x15b3;
const MT2894: u16 = 0x101f;
const POLL_MS: u64 = 1;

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
    dev: PciDevice,
    stopped: AtomicBool,
}

static PORTS: Once<Vec<&'static Port>> = Once::new();

impl Port {
    fn poll(&'static self) {
        while !task::stopping() && !self.stopped.load(Ordering::Acquire) {
            softirq::raise_mask(net::device::RX_MASK | (1 << softirq::TYPE_NET_TX));
            if let Some(mut control) = self.control.try_lock() {
                let Control { hca, pci, events } = &mut *control;
                events.poll(hca, pci);
            }
            task::sleep(Duration::from_millis(POLL_MS));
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
    type Tx = eth::Tx;
    type Rx = eth::Rx;

    fn flush_tx(&'static self, tx: &mut eth::Tx, queue: &mut net::TxQueue<'_>) {
        if !self.stopped.load(Ordering::Acquire) {
            tx.flush(queue);
        }
    }

    fn process_rx(&'static self, rx: &mut eth::Rx, queue: &mut net::RxQueue<'_>) {
        if !self.stopped.load(Ordering::Acquire) {
            rx.receive(queue);
        }
    }
}

fn open(dev: PciDevice) -> Option<&'static Port> {
    let mut name = [0; net::device::ETH_NAME_MAX];
    let name = net::free_eth_name(&mut name)?;
    let mut pci = pci::PciIo::new(dev).ok()?;
    let mut hca = hca::open(&mut pci).ok()?;
    let Ok(data) = eth::open(&mut hca, &mut pci) else {
        hca::close(hca, &mut pci);
        return None;
    };
    let eth::Eth { mac, tx, rx, events, .. } = data;
    let link = events.link;
    let port: &'static Port = Box::leak(Box::new(Port {
        control: TryLock::new(Control { hca, pci, events }),
        dev,
        stopped: AtomicBool::new(false),
    }));
    if net::register(name, mac, port, tx, rx).is_none() {
        port.quiesce();
        return None;
    }
    if let Some(task) = task::spawn_for("mlx5/poll", port, Port::poll) {
        // The driver is permanent. The task ends with the kernel.
        core::mem::forget(task);
    } else {
        alarm!("mlx5: {name}: cannot start polling task");
        port.quiesce();
        return None;
    }
    say!("mlx5: {name} {} link {} (polling)", eth::Mac(mac), if link { "up" } else { "down" });
    Some(port)
}

pub fn init() {
    let mut ports = Vec::new();
    let mut start = 0;
    while let Some((index, dev)) = kcore::pci::find_device_from(MELLANOX, MT2894, start) {
        start = index + 1;
        say!("mlx5: ConnectX-6 Lx at {:02x}:{:02x}.{}", dev.bus, dev.slot, dev.func);
        if let Some(port) = open(dev) {
            ports.push(port);
        } else {
            alarm!("mlx5: initialization failed for {:02x}:{:02x}.{}", dev.bus, dev.slot, dev.func);
        }
    }
    assert!(PORTS.set(ports).is_ok());
}

pub fn shutdown() {
    if let Some(ports) = PORTS.get() {
        for port in ports {
            port.quiesce();
        }
    }
}
