/* ConnectX-3/3 Pro Ethernet. Hardware protocols are adapted from the MIT
 * licensed stormnic-mlx4 project; see LICENSE and NOTICE in this crate. */
#![no_std]

extern crate alloc;

macro_rules! say {
    ($($t:tt)*) => { kcore::klog!(0, $($t)*) };
}
macro_rules! trace {
    ($($t:tt)*) => { kcore::klog!(0, $($t)*) };
}
macro_rules! alarm {
    ($($t:tt)*) => { kcore::klog!(0, $($t)*) };
}
macro_rules! note {
    ($loud:expr, $($t:tt)*) => {
        if $loud { say!($($t)*) } else { trace!($($t)*) }
    };
}

mod bars;
mod diag;
mod dma;
mod eth;
mod fw;
mod hcr;
mod mcg;
mod module;
mod pci;
mod rss;
mod sent;
mod time;

use alloc::boxed::Box;
use alloc::sync::Arc;
use alloc::vec::Vec;

use core::fmt::Write;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};

use eth::{RxPort, TxPort};
use kcore::cmd::{Command, Output};
use kcore::msix;
use kcore::once::OnceBox;
use kcore::sync::{Mutex, SpinLock};
use kcore::{pci as kernel_pci, softirq, timer};
use net::{Frame, NetDriver, RxQueue, TxQueue};

use crate::pci::PciIo;

const DUMP_HELP: &str = "mlxdump [n] - dump the nth mlx4's EQ, CQs and QPs";
const _: () = assert!(DUMP_HELP.len() <= kcore::cmd::HELP_MAX, "`help` would cut it short");

const VENDOR: u16 = 0x15b3;
const DEVICES: [u16; 2] = [0x1003, 0x1007];
const PCI_CAP_MSIX: u8 = 0x11;
const RX_BUDGET: usize = 64;
const POLL_MS: u64 = 1;

struct PortQueues {
    number: u8,
    steering_qpn: u32,
    tx_qpn: u32,
    data: Vec<(u32, u32)>,
    tx_cqn: u32,
}

struct HcaState {
    hca: fw::Hca,
    pci: PciIo,
    eqn: u32,
    ports: Vec<PortQueues>,
    events: Option<&'static HcaEvents>,
    event_timer: Option<timer::Timer>,
    irq: Option<msix::MsixInterrupt>,
}

struct EventState {
    ethernet: Option<eth::Eth>,
    pci: PciIo,
}

/// One shared EQ's interrupt and the RX polling state. Entry 0 is masked by
/// the handler and unmasked only when no port has another full RX budget.
struct HcaEvents {
    state: SpinLock<EventState>,
    msix: Option<Arc<msix::MsixTable>>,
    busy: AtomicU32,
    irqs: AtomicU64,
    irq_enabled: AtomicBool,
}

impl HcaEvents {
    fn new(pci: PciIo, msix: Option<Arc<msix::MsixTable>>)
        -> (Option<&'static Self>, Option<msix::MsixInterrupt>)
    {
        let state = match SpinLock::new(EventState { ethernet: None, pci }) {
            Some(state) => state,
            None => return (None, None),
        };
        let events = Box::leak(Box::new(Self {
            state,
            msix: msix.clone(),
            busy: AtomicU32::new(0),
            irqs: AtomicU64::new(0),
            irq_enabled: AtomicBool::new(false),
        }));
        let irq = msix.as_ref().and_then(|table| msix::MsixInterrupt::register_for(table, 0, events, Self::interrupt));
        events.irq_enabled.store(irq.is_some(), Ordering::Release);
        if msix.is_some() && irq.is_none() {
            kcore::klog!(0, "mlx4: cannot register the MSI-X handler; timer polling remains");
        }
        (Some(events), irq)
    }

    fn start(&self, ethernet: eth::Eth) {
        let mut state = self.state.lock();
        let EventState { ethernet: current, pci } = &mut *state;
        current.insert(ethernet).arm(pci);
    }

    fn interrupt(&'static self) {
        self.irqs.fetch_add(1, Ordering::Relaxed);
        if let Some(table) = &self.msix {
            table.mask(0);
        }
        softirq::raise_mask(net::device::RX_MASK);
    }

    fn unmask(&self) {
        if self.irq_enabled.load(Ordering::Acquire) && self.busy.load(Ordering::Acquire) == 0 {
            if let Some(table) = &self.msix {
                table.unmask(0);
            }
        }
    }

    fn poll(&self) {
        {
            let mut state = self.state.lock();
            let EventState { ethernet, pci } = &mut *state;
            if let Some(ethernet) = ethernet {
                ethernet.poll(pci);
            }
        }
        self.unmask();
    }

    fn finish_rx(&self, port_bit: u32, more: bool) {
        if more {
            self.busy.fetch_or(port_bit, Ordering::AcqRel);
        } else {
            self.busy.fetch_and(!port_bit, Ordering::AcqRel);
        }
        Self::poll(self);
    }
}

static HCAS: OnceBox<Mutex<Vec<HcaState>>> = OnceBox::new();

fn hcas() -> Option<&'static Mutex<Vec<HcaState>>> {
    HCAS.get_or_try_init(|| Some(Box::new(Mutex::new(Vec::new())?)))
}

fn dump_queue(out: &mut Output, hca: &mut fw::Hca, pci: &mut PciIo, port: u8, kind: &str, lane: Option<usize>, qpn: u32, cqn: u32) {
    let lane = lane.map_or_else(|| alloc::string::String::new(), |lane| alloc::format!(" lane {}", lane));
    match hca.hcr.with_out(pci, hcr::QUERY_CQ, 0, cqn) {
        Ok(()) => {
            let context = hca.hcr.outbox.be32(0x0c);
            let comp_eqn = hca.hcr.outbox.u8(0x17);
            let _ = writeln!(out, "port {} {}{} cqn {:#x}: context {:#010x}, eq {:#x}; full mailbox in dmesg",
                port, kind, lane, cqn, context, comp_eqn);
            eth::dump_qp_mailbox(&hca.hcr.outbox);
        }
        Err(e) => {
            out.set_status(1);
            let _ = writeln!(out, "port {} {}{} cqn {:#x}: QUERY_CQ: {}", port, kind, lane, cqn, e);
        }
    }
    match hca.hcr.with_out(pci, hcr::QUERY_QP, 0, qpn) {
        Ok(()) => {
            let context = hca.hcr.outbox.be32(0x08);
            let _ = writeln!(out, "port {} {}{} qpn {:#x}: context {:#010x}; full mailbox in dmesg",
                port, kind, lane, qpn, context);
            eth::dump_qp_mailbox(&hca.hcr.outbox);
        }
        Err(e) => {
            out.set_status(1);
            let _ = writeln!(out, "port {} {}{} qpn {:#x}: QUERY_QP: {}", port, kind, lane, qpn, e);
        }
    }
}

fn dump(args: &str, out: &mut Output) {
    let n = match args.trim() {
        "" => 0,
        word => match word.parse::<usize>() {
            Ok(n) => n,
            Err(_) => {
                out.set_status(2);
                let _ = writeln!(out, "usage: mlxdump [n]");
                return;
            }
        },
    };
    let Some(states) = HCAS.get() else {
        out.set_status(1);
        let _ = writeln!(out, "mlxdump: no cards");
        return;
    };
    let mut states = states.lock();
    let Some(state) = states.get_mut(n) else {
        out.set_status(1);
        let _ = writeln!(out, "mlxdump: no card {}", n);
        return;
    };
    if let Some(events) = state.events {
        let dev = state.pci.device();
        let control = dev.find_capability(PCI_CAP_MSIX).map_or(0, |cap| dev.read_config16(u16::from(cap) + 2));
        let _ = writeln!(out, "events: irq {}, busy {:#x}, enabled {}, MSI-X control {:#06x}",
            events.irqs.load(Ordering::Relaxed), events.busy.load(Ordering::Relaxed),
            events.irq_enabled.load(Ordering::Relaxed), control);
    }
    let HcaState { eqn, hca, pci, ports, .. } = state;
    match hca.hcr.with_out(pci, hcr::QUERY_EQ, 0, *eqn) {
        Ok(()) => {
            let flags = hca.hcr.outbox.be32(0);
            let intr = hca.hcr.outbox.u8(0x0d);
            let _ = writeln!(out, "eq {:#x}: flags {:#010x}, intr {}; full mailbox in dmesg", eqn, flags, intr);
            eth::dump_qp_mailbox(&hca.hcr.outbox);
        }
        Err(e) => {
            out.set_status(1);
            let _ = writeln!(out, "eq {:#x}: QUERY_EQ: {}", eqn, e);
        }
    }
    for port in ports {
        if let Some(&(_, cqn)) = port.data.first() {
            dump_queue(out, hca, pci, port.number, "steer", None, port.steering_qpn, cqn);
        }
        for (lane, &(qpn, cqn)) in port.data.iter().enumerate() {
            dump_queue(out, hca, pci, port.number, "rx", Some(lane), qpn, cqn);
        }
        dump_queue(out, hca, pci, port.number, "tx", None, port.tx_qpn, port.tx_cqn);
    }
    hca.hcr.log_catas(pci);
}

struct Mlx4Device {
    name: [u8; net::device::ETH_NAME_MAX],
    name_len: usize,
    events: Option<&'static HcaEvents>,
    /// The first of this port's `RX_LANES` bits in the HCA's busy mask.
    port_bit: u32,
}

impl Mlx4Device {
    fn name(&self) -> &str {
        core::str::from_utf8(&self.name[..self.name_len]).unwrap_or("eth?")
    }

    fn wake_queues(_dev: &'static Mlx4Device) {
        /* flush_tx is also what reaps completions. A full queue can sleep
         * with no new frame to call it, so poll both directions. */
        softirq::raise_mask(net::device::RX_MASK | (1 << softirq::TYPE_NET_TX));
    }

    fn poll_task(dev: &'static Mlx4Device) {
        /* A task's sleep reaches the local timer: Timer's 10 ms tick made
         * small bursts wait milliseconds for their next completion. */
        while !kcore::task::stopping() {
            Self::wake_queues(dev);
            kcore::task::sleep(kcore::time::Duration::from_millis(POLL_MS));
        }
    }
}

impl NetDriver for Mlx4Device {
    type Tx = TxPort;
    type Rx = RxPort;

    fn flush_tx(&'static self, tx: &mut TxPort, queue: &mut TxQueue<'_>) {
        let mut submitted = 0;
        while tx.can_send() {
            let Some(frame) = queue.dequeue() else {
                break;
            };
            match tx.send(frame.bytes()) {
                Ok(()) => submitted += 1,
                Err(e) => {
                    let why = match e {
                        eth::Send::Full => "ring full",
                        eth::Send::TooLong => "frame too long",
                        eth::Send::Broken => "queue broken",
                    };
                    kcore::klog!(0, "mlx4: {}: TX dropped: {}", self.name(), why);
                }
            }
            queue.done(frame);
        }
        if submitted != 0 && tx.doorbell().is_err() {
            kcore::klog!(0, "mlx4: {}: TX doorbell failed", self.name());
        }
    }

    fn process_rx(&'static self, rx: &mut RxPort, queue: &mut RxQueue<'_>) {
        let mut rounds = 0;
        for _ in 0..RX_BUDGET {
            let Some((mem, len)) = rx.peek_rx() else {
                break;
            };
            rounds += 1;
            let mut frame = match Frame::alloc_rx(len) {
                Some(frame) => frame,
                None => {
                    rx.pop_rx();
                    continue;
                }
            };
            mem.read(0, frame.data_raw_mut(len));
            frame.set_len(len);
            rx.pop_rx();
            queue.enqueue(frame);
        }
        let more = rounds == RX_BUDGET && rx.peek_rx().is_some();
        if more {
            softirq::raise(net::device::RX_TYPES[rx.lane()]);
        } else {
            rx.arm();
        }
        if let Some(events) = self.events {
            events.finish_rx(self.port_bit << rx.lane(), more);
        }
    }
}

pub fn init() {
    for device_id in DEVICES {
        let mut start = 0;
        loop {
            match kernel_pci::find_device_from(VENDOR, device_id, start) {
                None => break,
                Some((index, dev)) => {
                    kcore::klog!(0, "mlx4: found {:04x}:{:04x} at {:02x}:{:02x}.{}",
                        VENDOR, device_id, dev.bus, dev.slot, dev.func);
                    init_device(&dev);
                    start = index + 1;
                }
            }
        }
    }
}

fn init_device(dev: &kernel_pci::PciDevice) {
    let mut pci = match PciIo::new(dev) {
        Ok(pci) => pci,
        Err(_) => {
            kcore::klog!(0, "mlx4: cannot map the PCI BARs");
            return;
        }
    };
    let (mut hca, setup) = match fw::open(&mut pci) {
        Ok(opened) => opened,
        Err(_) => {
            kcore::klog!(0, "mlx4: firmware bring-up failed");
            return;
        }
    };
    let msix = msix::MsixTable::new(dev).and_then(|table| {
        if table.is_ready() && table.table_size() > 1 {
            Some(Arc::new(table))
        } else {
            None
        }
    });
    let (events, irq) = HcaEvents::new(pci.clone(), msix);
    // One EQ carries asynchronous and completion events, so it uses MSI-X entry 0.
    let intr = 0;
    let mut ethernet = match eth::open(&mut hca, &mut pci, &setup, intr) {
        Ok(ethernet) => ethernet,
        Err(_) => {
            kcore::klog!(0, "mlx4: Ethernet bring-up failed");
            drop(irq);
            fw::close(hca, &mut pci);
            return;
        }
    };
    ethernet.wait_link(&mut hca, &mut pci, 5000);

    let eqn = ethernet.eqn();
    let ports = core::mem::take(&mut ethernet.ports);
    if let Some(events) = events {
        events.start(ethernet);
    }
    let mut registered = 0;
    let mut qpns = Vec::new();
    for port in ports {
        let mac = port.mac();
        let port_number = port.num();
        let (steering_qpn, tx_qpn, data, tx_cqn) = port.queue_report();
        qpns.push(PortQueues { number: port_number, steering_qpn, tx_qpn, data, tx_cqn });
        let (rx, tx) = port.into_halves(pci.clone());
        let mut name = [0u8; net::device::ETH_NAME_MAX];
        let name_len = match net::free_eth_name(&mut name) {
            Some(name) => name.len(),
            None => {
                kcore::klog!(0, "mlx4: no ethN name left");
                continue;
            }
        };
        let dev: &'static Mlx4Device = Box::leak(Box::new(Mlx4Device {
            name,
            name_len,
            events,
            port_bit: rss::busy_bit(port_number, 0, net::device::RX_LANES),
        }));
        if net::register_lanes(dev.name(), mac, dev, tx, rx).is_none() {
            kcore::klog!(0, "mlx4: cannot register port {}", port_number);
            continue;
        }
        match kcore::task::spawn_for("mlx4/poll", dev, Mlx4Device::poll_task) {
            Some(task) => core::mem::forget(task),
            None => match timer::Timer::start_for(kcore::time::Duration::from_millis(POLL_MS), dev, Mlx4Device::wake_queues) {
                Some(timer) => timer.leak(),
                None => kcore::klog!(0, "mlx4: {}: cannot start the receive poll", dev.name()),
            },
        }
        registered += 1;
        kcore::klog!(0, "mlx4: port {} registered as {}", port_number, dev.name());
    }

    if registered == 0 {
        drop(irq);
        fw::close(hca, &mut pci);
        return;
    }
    match hcas() {
        Some(states) => {
            let mut states = states.lock();
            let mut event_timer = None;
            if let Some(events) = events {
                event_timer = match timer::Timer::start_for(kcore::time::Duration::from_millis(1), events, HcaEvents::poll) {
                    Some(timer) => Some(timer),
                    None => {
                        kcore::klog!(0, "mlx4: cannot start the event poll");
                        None
                    }
                };
            }
            states.push(HcaState { hca, pci, eqn, ports: qpns, events, event_timer, irq });
            if states.len() == 1 {
                if let Ok(cmd) = Command::register("mlxdump", DUMP_HELP, dump) {
                    core::mem::forget(cmd);
                }
            }
        }
        None => {
            kcore::klog!(0, "mlx4: cannot retain the HCA state; leaving it running");
            core::mem::forget((hca, pci, events, irq));
        }
    }
}

pub fn shutdown() {
    if let Some(states) = HCAS.get() {
        for state in states.lock().iter_mut() {
            drop(state.event_timer.take());
            if let Some(events) = state.events {
                events.irq_enabled.store(false, Ordering::Release);
            }
            drop(state.irq.take());
            if let Some(events) = state.events {
                let _events = events.state.lock();
            }
            fw::quiesce(&mut state.hca, &mut state.pci);
        }
    }
    kcore::klog!(0, "mlx4: shutdown complete");
}
