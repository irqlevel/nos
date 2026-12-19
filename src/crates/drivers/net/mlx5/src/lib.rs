//! ConnectX-6 Lx Ethernet, one polled queue pair per physical function.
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

// A slot per probed function. A refused registration never aliases the next
// function's poller, even if it is given the same ethN name.
static PORTS: Once<Vec<Option<&'static Port>>> = Once::new();

fn poll_slot(slot: usize) {
    // Boot publishes the complete table before it enables scheduling.
    while !task::stopping() {
        if let Some(ports) = PORTS.get() {
            if let Some(port) = ports[slot] {
                port.poll();
            }
            return;
        }
        task::sleep(Duration::from_millis(POLL_MS));
    }
}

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

pub fn init() {
    let mut ports = Vec::new();
    let mut start = 0;
    while let Some((index, dev)) = kcore::pci::find_device_from(MELLANOX, MT2894, start) {
        start = index + 1;
        say!("mlx5: ConnectX-6 Lx at {:02x}:{:02x}.{}", dev.bus, dev.slot, dev.func);
        let port = start::open(dev, ports.len());
        ports.push(port);
        if port.is_none() {
            alarm!("mlx5: initialization failed for {:02x}:{:02x}.{}", dev.bus, dev.slot, dev.func);
        }
    }
    assert!(PORTS.set(ports).is_ok());
}

pub fn shutdown() {
    if let Some(ports) = PORTS.get() {
        for port in ports.iter().flatten() {
            port.quiesce();
        }
    }
}
