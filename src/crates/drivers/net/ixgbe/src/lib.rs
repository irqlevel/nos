//! Intel X552 and 82599ES SFP+ Ethernet: four RSS receive and four transmit
//! queues, advanced one-buffer descriptors, and no SR-IOV.
//! The descriptor ring implementation is shared with igb.

#![no_std]
extern crate alloc;

use alloc::{boxed::Box, vec::Vec};
use core::fmt::Write;
use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};

use igb::desc::{RxRing, TxRing, DESC_BYTES, RING_PAGES, RING_SIZE, RX_BUF_SIZE};
use kcore::cmd::{Command, Output};
use kcore::once::Once;
use kcore::sync::IrqSpinLock;
use kcore::{dma, io, klog, msix, pci, softirq};
use net::device::ETH_NAME_MAX;
use net::{Frame, FrameQueue, NetDriver, RxQueue, TxQueue};

mod regs;
mod rss;
mod sfp;
use regs::*;
use rss::{OTHER_VECTOR, QUEUES};

const MAX_DEVICES: usize = 4;
static DEVICES: [Once<&'static IxgbeDevice>; MAX_DEVICES] = [const { Once::new() }; MAX_DEVICES];
static DEVICE_COUNT: AtomicU32 = AtomicU32::new(0);

// BAR0 on a dual-port X520 can be just 512 KiB. All PF registers
// used here, including FACTPS, lie in the first 128 KiB. The MSI-X
// table is mapped separately through the capability's own BAR.
const BAR_MAP_PAGES: usize = 32;
const RX_BUDGET: u32 = 64;
const MAX_POLLS: u32 = 8;
const TX_RS_EVERY: u32 = 32;
const EITR_US: u32 = 2;
const NS_PER_US: u64 = 1000;
const SPIN_PER_US: u64 = 200;
const SPIN_MIN: u64 = 1000;

struct Irqs {
    _queues: [msix::MsixInterrupt; QUEUES],
    _other: msix::MsixInterrupt,
    _table: msix::MsixTable,
}

pub struct RxLane {
    ring: RxRing,
    lane: usize,
}

pub struct TxLane {
    ring: TxRing,
    lane: usize,
}

struct IxgbeDevice {
    chip: Mac,
    irqs: IrqSpinLock<Option<Irqs>>,
    name: [u8; ETH_NAME_MAX],
    name_len: usize,
    link_event: AtomicU32,
    rx_head_status: [AtomicU32; QUEUES],
    tx_packets: AtomicU64,
    rx_packets: AtomicU64,
    rx_dropped: AtomicU64,
    isr_queue: [AtomicU64; QUEUES],
    isr_other: AtomicU64,
    _bar_mapping: dma::PhysMapping,
    regs: io::MmioRegion,
}

impl IxgbeDevice {
    fn name(&self) -> &str {
        core::str::from_utf8(&self.name[..self.name_len]).unwrap_or("eth?")
    }

    fn mask_rx(&self, lane: usize) {
        self.regs.write32(EIMC, 1 << lane);
    }

    fn arm_rx(&self, lane: usize) {
        self.regs.write32(EIMS, 1 << lane);
    }

    fn quiesce(&self) {
        stop_engines(&self.regs);
        let irqs = self.irqs.lock().take();
        drop(irqs);
    }

    fn handle_link_event(&self) {
        if self.link_event.swap(0, Ordering::AcqRel) != 0 {
            trace_link(&self.regs);
        }
    }

    fn refill_rx(&self, lane: usize, ring: &mut RxRing) {
        while ring.desc_unused() > 0 {
            match Frame::alloc_rx(RX_BUF_SIZE) {
                Some(frame) => {
                    if ring.post_next(frame).is_none() {
                        break;
                    }
                }
                None => {
                    self.rx_dropped.fetch_add(1, Ordering::Relaxed);
                    break;
                }
            }
        }
        if ring.needs_tail_write() {
            kcore::barrier::dma_wmb();
            self.regs.write32(RDT0 + lane * QUEUE_STRIDE, ring.tail());
            ring.mark_tail_written();
        }
    }

    fn poll_rx(&self, lane: usize, ring: &mut RxRing, up: &mut RxQueue<'_>) {
        let mut polls = 0;
        loop {
            self.handle_link_event();
            let mut batch = FrameQueue::new();
            let mut taken = 0u32;
            loop {
                if taken >= RX_BUDGET {
                    break;
                }
                let (mut frame, status, len) = match ring.harvest() {
                    None => break,
                    Some(triple) => triple,
                };
                taken += 1;
                if status & RXD_ERR_FRAME_MASK != 0 || status & RXD_STAT_EOP == 0 || len == 0 {
                    self.rx_dropped.fetch_add(1, Ordering::Relaxed);
                    frame.set_len(0);
                    let _ = ring.post_next(frame);
                    continue;
                }
                frame.set_len(len);
                self.rx_packets.fetch_add(1, Ordering::Relaxed);
                batch.push(frame);
            }
            up.deliver(&mut batch);
            self.refill_rx(lane, ring);

            if taken >= RX_BUDGET {
                softirq::raise(net::device::RX_TYPES[lane]);
                return;
            }
            if !ring.has_work() {
                self.arm_rx(lane);
                if !ring.has_work() {
                    return;
                }
                self.mask_rx(lane);
            }
            polls += 1;
            if polls >= MAX_POLLS {
                softirq::raise(net::device::RX_TYPES[lane]);
                return;
            }
        }
    }
}

fn udelay(us: u64) {
    let budget = us.saturating_mul(SPIN_PER_US).max(SPIN_MIN);
    if kcore::hpet::is_available() {
        let start = kcore::hpet::read_ns();
        let want = us.saturating_mul(NS_PER_US);
        let mut left = budget;
        while kcore::hpet::read_ns().wrapping_sub(start) < want {
            core::hint::spin_loop();
            left = left - 1;
            if left == 0 {
                return;
            }
        }
        return;
    }
    for _ in 0..budget {
        core::hint::spin_loop();
    }
}

fn wait_for<F: FnMut() -> bool>(us: u64, tries: u32, mut cond: F) -> bool {
    for _ in 0..tries {
        if cond() {
            return true;
        }
        udelay(us);
    }
    cond()
}

fn stop_engines(regs: &io::MmioRegion) {
    regs.write32(EIMC, u32::MAX);
    regs.write32(RXCTRL, 0);
    regs.write32(DMATXCTL, 0);
    for i in 0..QUEUE_COUNT {
        regs.write32(RXDCTL0 + i * QUEUE_STRIDE, RXDCTL_SWFLSH);
        regs.write32(TXDCTL0 + i * QUEUE_STRIDE, TXDCTL_SWFLSH);
    }
    let _ = regs.read32(STATUS);
}

fn reset(regs: &io::MmioRegion) -> bool {
    stop_engines(regs);
    let reset = if regs.read32(LINKS) & LINKS_UP != 0 {
        CTRL_RST
    } else {
        CTRL_LNK_RST
    };
    regs.write32(CTRL, regs.read32(CTRL) | reset);
    let _ = regs.read32(STATUS);
    if !wait_for(1, 20, || regs.read32(CTRL) & CTRL_RST_MASK == 0) {
        return false;
    }
    udelay(50_000);
    true
}

fn read_mac(regs: &io::MmioRegion) -> Option<[u8; 6]> {
    let lo = regs.read32(RAL0);
    let hi = regs.read32(RAH0);
    if hi & RAH_AV == 0 || lo == 0 && hi & 0xFFFF == 0 {
        return None;
    }
    Some([
        lo as u8,
        (lo >> 8) as u8,
        (lo >> 16) as u8,
        (lo >> 24) as u8,
        hi as u8,
        (hi >> 8) as u8,
    ])
}

fn write_mac(regs: &io::MmioRegion, mac: &[u8; 6]) {
    regs.write32(RAL0, u32::from_le_bytes([mac[0], mac[1], mac[2], mac[3]]));
    regs.write32(RAH0, u32::from_le_bytes([mac[4], mac[5], 0, 0]) | RAH_AV);
    for i in 1..FILTER_ENTRIES {
        regs.write32(ral(i), 0);
        regs.write32(rah(i), 0);
    }
    for i in 0..FILTER_ENTRIES {
        regs.write32(MTA0 + i * 4, 0);
    }
}

fn trace_link(regs: &io::MmioRegion) {
    let links = regs.read32(LINKS);
    if links & LINKS_UP == 0 {
        klog!(0, "ixgbe: link down");
        return;
    }
    let speed = match links & LINKS_SPEED_MASK {
        LINKS_SPEED_10G => 10_000,
        LINKS_SPEED_1G => 1000,
        LINKS_SPEED_100M => 100,
        _ => 0,
    };
    klog!(0, "ixgbe: link up, {} Mbit/s, LINKS {:#x}", speed, links);
}

fn queue_isr(dev: &'static IxgbeDevice, lane: usize) {
    dev.isr_queue[lane].fetch_add(1, Ordering::Relaxed);
    dev.mask_rx(lane);
    dev.regs.write32(EICR, 1 << lane);
    softirq::raise(net::device::TX_TYPES[lane]);
    softirq::raise(net::device::RX_TYPES[lane]);
}

fn isr0(dev: &'static IxgbeDevice) {
    queue_isr(dev, 0);
}

fn isr1(dev: &'static IxgbeDevice) {
    queue_isr(dev, 1);
}

fn isr2(dev: &'static IxgbeDevice) {
    queue_isr(dev, 2);
}

fn isr3(dev: &'static IxgbeDevice) {
    queue_isr(dev, 3);
}

fn isr_other(dev: &'static IxgbeDevice) {
    dev.isr_other.fetch_add(1, Ordering::Relaxed);
    dev.regs.write32(EIMC, EICR_LSC);
    let cause = dev.regs.read32(EICS) & 0xffff_0000;
    dev.regs.write32(EICR, cause);
    if cause & EICR_LSC != 0 {
        dev.link_event.store(1, Ordering::Release);
        softirq::raise(net::device::RX_TYPES[0]);
    }
    dev.regs.write32(EIMS, EICR_LSC);
}

impl NetDriver for IxgbeDevice {
    type Tx = TxLane;
    type Rx = RxLane;

    fn flush_tx(&'static self, lane: &mut TxLane, stack: &mut TxQueue<'_>) {
        lane.ring.reap_completed(stack);
        let mut submitted = 0u32;
        while lane.ring.can_submit() {
            let frame = match stack.dequeue() {
                None => break,
                Some(f) => f,
            };
            let rs = (submitted + 1) % TX_RS_EVERY == 0;
            if let Err(frame) = lane.ring.submit(frame, rs) {
                stack.done(frame);
                break;
            }
            submitted += 1;
        }
        if submitted != 0 {
            lane.ring.report_last();
            self.tx_packets
                .fetch_add(submitted as u64, Ordering::Relaxed);
            kcore::barrier::dma_wmb();
            self.regs
                .write32(TDT0 + lane.lane * QUEUE_STRIDE, lane.ring.tail());
        }
    }

    fn process_rx(&'static self, lane: &mut RxLane, up: &mut RxQueue<'_>) {
        self.poll_rx(lane.lane, &mut lane.ring, up);
        self.rx_head_status[lane.lane].store(lane.ring.head_status(), Ordering::Relaxed);
    }
}

fn find_mmio_bar(pci_dev: &pci::PciDevice) -> u64 {
    let bar0 = pci_dev.get_bar(0);
    if bar0 & 1 != 0 {
        return 0;
    }
    if (bar0 >> 1) & 0x3 == 0x2 {
        pci_dev.bar_address(0)
    } else {
        (bar0 & !0xFu32) as u64
    }
}

fn attach_interrupt(pci_dev: &pci::PciDevice, dev: &'static IxgbeDevice) -> bool {
    let Some(table) = msix::MsixTable::new(pci_dev) else {
        return false;
    };
    if table.table_size() <= OTHER_VECTOR as u16 {
        return false;
    }
    let Some(q0) = msix::MsixInterrupt::register_for(&table, 0, dev, isr0) else {
        return false;
    };
    let Some(q1) = msix::MsixInterrupt::register_for(&table, 1, dev, isr1) else {
        return false;
    };
    let Some(q2) = msix::MsixInterrupt::register_for(&table, 2, dev, isr2) else {
        return false;
    };
    let Some(q3) = msix::MsixInterrupt::register_for(&table, 3, dev, isr3) else {
        return false;
    };
    let Some(other) =
        msix::MsixInterrupt::register_for(&table, OTHER_VECTOR as u16, dev, isr_other)
    else {
        return false;
    };
    let _queues = [q0, q1, q2, q3];
    klog!(
        0,
        "ixgbe: MSI-X {} queue vectors + other {}, {} entries",
        QUEUES,
        other.vector(),
        table.table_size()
    );
    *dev.irqs.lock() = Some(Irqs {
        _queues,
        _other: other,
        _table: table,
    });
    true
}

fn arm_msix(regs: &io::MmioRegion) {
    for lane in 0..QUEUES {
        regs.write32(
            EITR0 + lane * 4,
            (EITR_US << EITR_INTERVAL_SHIFT) | EITR_CNT_WDIS,
        );
    }
    for pair in 0..QUEUES / 2 {
        regs.write32(IVAR0 + pair * 4, rss::ivar(pair));
    }
    regs.write32(IVAR_MISC, (IVAR_VALID | OTHER_VECTOR as u32) << 8);
    regs.write32(EIAC, 0);
    regs.write32(EIAM, EICR_QUEUE_MASK);
    regs.write32(
        GPIE,
        GPIE_MSIX_MODE | GPIE_OCD | GPIE_EIAME | GPIE_PBA_SUPPORT,
    );
    let cause = regs.read32(EICR);
    regs.write32(EICR, cause);
    regs.write32(EIMS, EICR_QUEUE_MASK | EICR_LSC);
}

impl sfp::Registers for io::MmioRegion {
    fn read(&self, reg: usize) -> u32 { self.read32(reg) }
    fn write(&self, reg: usize, value: u32) { self.write32(reg, value); }
    fn delay_us(&self, us: u64) { udelay(us); }
}

fn init_device(pci_dev: &pci::PciDevice, chip: Mac) {
    let idx = DEVICE_COUNT.load(Ordering::Relaxed);
    if idx as usize >= MAX_DEVICES {
        klog!(0, "ixgbe: too many devices");
        return;
    }
    pci_dev.enable_bus_mastering();
    let bar_phys = find_mmio_bar(pci_dev);
    if bar_phys == 0 {
        klog!(0, "ixgbe: no MMIO BAR");
        return;
    }
    let Some(bar_mapping) = dma::PhysMapping::map(bar_phys, BAR_MAP_PAGES) else {
        klog!(0, "ixgbe: could not map BAR {:#x}", bar_phys);
        return;
    };
    let regs = bar_mapping.region();
    klog!(
        0,
        "ixgbe: {} at {:02x}:{:02x}.{}, BAR {:#x}",
        chip.name(),
        pci_dev.bus,
        pci_dev.slot,
        pci_dev.func,
        bar_phys
    );
    if !reset(&regs) {
        klog!(0, "ixgbe: reset timed out");
        stop_engines(&regs);
        return;
    }
    if chip == Mac::I82599 && !sfp::start(&regs) {
        klog!(0, "ixgbe: 82599 SFI not ready, AUTOC {:#x} AUTOC2 {:#x}",
            regs.read32(AUTOC), regs.read32(AUTOC2));
    }
    let Some(mac) = read_mac(&regs) else {
        klog!(0, "ixgbe: no valid station address in RAL0/RAH0");
        stop_engines(&regs);
        return;
    };
    klog!(
        0,
        "ixgbe: MAC {:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}",
        mac[0],
        mac[1],
        mac[2],
        mac[3],
        mac[4],
        mac[5]
    );

    let mut tx_lanes = Vec::new();
    for lane in 0..QUEUES {
        let Some(tx_dma) = dma::DmaBuffer::new(RING_PAGES) else {
            stop_engines(&regs);
            return;
        };
        let Some(ring) = TxRing::new(tx_dma) else {
            klog!(0, "ixgbe: no memory for TX ring {}", lane);
            stop_engines(&regs);
            return;
        };
        tx_lanes.push(TxLane { ring, lane });
    }
    let mut rx_lanes = Vec::new();
    let rx_head_status = [const { AtomicU32::new(0) }; QUEUES];
    for lane in 0..QUEUES {
        let Some(rx_dma) = dma::DmaBuffer::new(RING_PAGES) else {
            stop_engines(&regs);
            return;
        };
        let mut ring = match RxRing::new(rx_dma) {
            Some(ring) => ring,
            None => {
                klog!(0, "ixgbe: no memory for RX ring {}", lane);
                stop_engines(&regs);
                return;
            }
        };
        while ring.desc_unused() > 0 {
            match Frame::alloc_rx(RX_BUF_SIZE) {
                Some(frame) => {
                    if ring.post_next(frame).is_none() {
                        break;
                    }
                }
                None => {
                    klog!(
                        0,
                        "ixgbe: RX lane {} has only {} buffers",
                        lane,
                        ring.tail()
                    );
                    break;
                }
            }
        }
        rx_head_status[lane].store(ring.head_status(), Ordering::Relaxed);
        rx_lanes.push(RxLane { ring, lane });
    }

    for (lane, rx) in rx_lanes.iter_mut().enumerate() {
        let at = lane * QUEUE_STRIDE;
        regs.write32(RDBAL0 + at, rx.ring.phys as u32);
        regs.write32(RDBAH0 + at, (rx.ring.phys >> 32) as u32);
        regs.write32(RDLEN0 + at, (RING_SIZE * DESC_BYTES) as u32);
        regs.write32(RDH0 + at, 0);
        regs.write32(RDT0 + at, 0);
        regs.write32(
            SRRCTL0 + lane * 4,
            (RX_BUF_SIZE as u32 >> SRRCTL_BSIZEPKT_SHIFT)
                | SRRCTL_BSIZEHDR_256
                | SRRCTL_DESCTYPE_ADV_ONEBUF,
        );
        regs.write32(DCA_RXCTRL0 + lane * 4, 0);
        regs.write32(
            RXDCTL0 + at,
            (regs.read32(RXDCTL0 + at) & !RXDCTL_SWFLSH) | RXDCTL_ENABLE,
        );
        if !wait_for(1000, 10, || regs.read32(RXDCTL0 + at) & RXDCTL_ENABLE != 0) {
            klog!(0, "ixgbe: RX queue {} did not enable", lane);
            stop_engines(&regs);
            return;
        }
        kcore::barrier::dma_wmb();
        regs.write32(RDT0 + at, rx.ring.tail());
        rx.ring.mark_tail_written();
    }
    regs.write32(
        RDRXCTL,
        (regs.read32(RDRXCTL) & !RDRXCTL_RSCFRSTSIZE_MASK)
            | RDRXCTL_CRCSTRIP
            | (if chip == Mac::X552 { RDRXCTL_AGGDIS } else { 0 })
            | RDRXCTL_RSCACKC
            | RDRXCTL_FCOE_WRFIX,
    );
    regs.write32(RXCSUM, RXCSUM_PCSD);
    regs.write32(RFCTL, RFCTL_RSC_DIS | RFCTL_NFSW_DIS | RFCTL_NFSR_DIS);
    regs.write32(PSRTYPE0, rss::psrtype());
    for (index, word) in rss::KEY.into_iter().enumerate() {
        regs.write32(RSSRK0 + index * 4, word);
    }
    for index in 0..rss::reta_registers(chip) {
        if let Some(reg) = rss::reta_offset(chip, index) {
            regs.write32(reg, rss::reta_word(index));
        }
    }
    regs.write32(MRQC, rss::mrqc());
    regs.write32(MTQC, 0);
    regs.write32(VT_CTL, 0);
    regs.write32(SECRXCTRL, SECRXCTRL_SECRX_DIS | SECRXCTRL_RX_DIS);
    if !wait_for(1000, 40, || {
        regs.read32(SECRXSTAT) & SECRXSTAT_SECRX_RDY != 0
    }) {
        klog!(0, "ixgbe: security receive path did not become ready");
        stop_engines(&regs);
        return;
    }
    regs.write32(SECRXCTRL, SECRXCTRL_SECRX_DIS);
    let _ = regs.read32(STATUS);
    regs.write32(
        HLREG0,
        (regs.read32(HLREG0) & !HLREG0_JUMBOEN) | HLREG0_RXCRCSTRP,
    );
    regs.write32(FCTRL, FCTRL_BAM | FCTRL_MPE | FCTRL_PMCF);
    regs.write32(MCSTCTRL, MCSTCTRL_MFE);
    write_mac(&regs, &mac);

    regs.write32(DMATXCTL, DMATXCTL_TE);
    for (lane, tx) in tx_lanes.iter().enumerate() {
        let at = lane * QUEUE_STRIDE;
        regs.write32(TDBAL0 + at, tx.ring.phys as u32);
        regs.write32(TDBAH0 + at, (tx.ring.phys >> 32) as u32);
        regs.write32(TDLEN0 + at, (RING_SIZE * DESC_BYTES) as u32);
        regs.write32(TDH0 + at, 0);
        regs.write32(TDT0 + at, 0);
        regs.write32(TXDCTL0 + at, TXDCTL_ENABLE | (1 << 16) | (1 << 8) | 32);
        if !wait_for(1000, 10, || regs.read32(TXDCTL0 + at) & TXDCTL_ENABLE != 0) {
            klog!(0, "ixgbe: TX queue {} did not enable", lane);
            stop_engines(&regs);
            return;
        }
    }
    regs.write32(RXCTRL, RXCTRL_RXEN);
    regs.write32(CTRL_EXT, regs.read32(CTRL_EXT) | CTRL_EXT_DRV_LOAD);

    let mut name_buf = [0u8; ETH_NAME_MAX];
    let name_len = match net::free_eth_name(&mut name_buf) {
        Some(name) => name.len(),
        None => {
            klog!(0, "ixgbe: no ethN name left");
            stop_engines(&regs);
            return;
        }
    };
    let dev: &'static IxgbeDevice = Box::leak(Box::new(IxgbeDevice {
        chip,
        irqs: IrqSpinLock::new(None),
        name: name_buf,
        name_len,
        link_event: AtomicU32::new(0),
        rx_head_status,
        tx_packets: AtomicU64::new(0),
        rx_packets: AtomicU64::new(0),
        rx_dropped: AtomicU64::new(0),
        isr_queue: [const { AtomicU64::new(0) }; QUEUES],
        isr_other: AtomicU64::new(0),
        _bar_mapping: bar_mapping,
        regs,
    }));
    if !attach_interrupt(pci_dev, dev) {
        klog!(0, "ixgbe: could not register MSI-X");
        dev.quiesce();
        return;
    }
    arm_msix(&dev.regs);
    trace_link(&dev.regs);
    if net::register_queues(dev.name(), mac, dev, tx_lanes, rx_lanes).is_none() {
        klog!(0, "ixgbe: NetDevice registration failed");
        dev.quiesce();
        return;
    }
    let _ = DEVICES[idx as usize].set(dev);
    DEVICE_COUNT.store(idx + 1, Ordering::Release);
    klog!(0, "ixgbe: device {} ready, {}", idx, dev.name());
}

fn functions() -> impl Iterator<Item = (pci::PciDevice, Mac)> {
    (0..pci::device_count()).filter_map(|index| {
        let dev = pci::get_device(index)?;
        let chip = Mac::identify(dev.vendor, dev.device)?;
        Some((dev, chip))
    })
}

/// Invoked on the BSP after PCI enumeration and before RX ring allocation.
pub fn pool_size(main: usize, other: usize) -> usize {
    let ports = functions().take(MAX_DEVICES).count();
    if ports == 0 { return main; }
    let base = if main == 0 { net::frame::DEFAULT_FRAME_COUNT } else { main };
    rss::pool(base, other, ports, RING_SIZE, kcore::system::memory().free_pages as usize)
}

pub fn init() {
    match Command::register(
        "ixgbedump",
        "ixgbedump [n] - chip, link and ring state of the nth ixgbe (0)",
        dump,
    ) {
        Ok(cmd) => core::mem::forget(cmd),
        Err(_) => klog!(0, "ixgbe: cannot register ixgbedump"),
    }
    // One scan keeps both families in PCI order, as in nos-install.
    for (dev, chip) in functions() {
        klog!(0, "ixgbe: found 8086:{:04x} at {:02x}:{:02x}.{}",
            dev.device, dev.bus, dev.slot, dev.func);
        init_device(&dev, chip);
    }
}

pub fn shutdown() {
    let count = (DEVICE_COUNT.load(Ordering::Relaxed) as usize).min(MAX_DEVICES);
    for dev in DEVICES.iter().take(count) {
        if let Some(dev) = dev.get() {
            dev.quiesce();
        }
    }
}

fn dump(args: &str, out: &mut Output) {
    let n = match args.trim() {
        "" => 0,
        word => match word.parse::<usize>() {
            Ok(n) if n < MAX_DEVICES => n,
            _ => {
                out.set_status(2);
                let _ = writeln!(out, "usage: ixgbedump [n] (0..{})", MAX_DEVICES - 1);
                return;
            }
        },
    };
    let Some(dev) = DEVICES[n].get() else {
        out.set_status(1);
        let _ = writeln!(out, "ixgbedump: no ixgbe {}", n);
        return;
    };
    let regs = &dev.regs;
    let _ = writeln!(out, "{} {} RSS entries", dev.chip.name(), rss::reta_registers(dev.chip) * 4);
    if dev.chip == Mac::I82599 {
        let _ = writeln!(out, "autoc {:#x} autoc2 {:#x} esdp {:#x} anlp1 {:#x}",
            regs.read32(AUTOC), regs.read32(AUTOC2), regs.read32(ESDP), regs.read32(ANLP1));
    }
    let _ = writeln!(
        out,
        "{}: ctrl {:#x} links {:#x} rxctrl {:#x} dmatxctl {:#x} mrqc {:#x} psrtype {:#x}",
        dev.name(),
        regs.read32(CTRL),
        regs.read32(LINKS),
        regs.read32(RXCTRL),
        regs.read32(DMATXCTL),
        regs.read32(MRQC),
        regs.read32(PSRTYPE0)
    );
    for lane in 0..QUEUES {
        let at = lane * QUEUE_STRIDE;
        let clean = regs.read32(RDH0 + at) as usize;
        let _ = writeln!(
            out,
            "rx{}: rxdctl {:#x} srrctl {:#x} rdh {} rdt {} poll head status {:#x} interrupts {}",
            lane,
            regs.read32(RXDCTL0 + at),
            regs.read32(SRRCTL0 + lane * 4),
            clean,
            regs.read32(RDT0 + at),
            dev.rx_head_status[lane].load(Ordering::Relaxed),
            dev.isr_queue[lane].load(Ordering::Relaxed)
        );
    }
    for lane in 0..QUEUES {
        let at = lane * QUEUE_STRIDE;
        let _ = writeln!(
            out,
            "tx{}: tdh {} tdt {} txdctl {:#x}",
            lane,
            regs.read32(TDH0 + at),
            regs.read32(TDT0 + at),
            regs.read32(TXDCTL0 + at)
        );
    }
    let _ = writeln!(out, "tx packets {}", dev.tx_packets.load(Ordering::Relaxed));
    let _ = writeln!(
        out,
        "msix gpie {:#x} eiac {:#x} eiam {:#x} ivar {:#x} {:#x} misc {:#x} eitr {:#x} {:#x} {:#x} {:#x}",
        regs.read32(GPIE),
        regs.read32(EIAC),
        regs.read32(EIAM),
        regs.read32(IVAR0),
        regs.read32(IVAR0 + 4),
        regs.read32(IVAR_MISC),
        regs.read32(EITR0),
        regs.read32(EITR0 + 4),
        regs.read32(EITR0 + 8),
        regs.read32(EITR0 + 12)
    );
    let _ = writeln!(
        out,
        "rx packets {} dropped {} other interrupts {}",
        dev.rx_packets.load(Ordering::Relaxed),
        dev.rx_dropped.load(Ordering::Relaxed),
        dev.isr_other.load(Ordering::Relaxed)
    );
    let _ = writeln!(
        out,
        "rdbal {:#x} rdbah {:#x} rdrxctl {:#x} hlreg {:#x} secrx {:#x} fctrl {:#x} rfctl {:#x} rah0 {:#x} eims {:#x} eicr {:#x}",
        regs.read32(RDBAL0),
        regs.read32(RDBAH0),
        regs.read32(RDRXCTL),
        regs.read32(HLREG0),
        regs.read32(SECRXCTRL),
        regs.read32(FCTRL),
        regs.read32(RFCTL),
        regs.read32(RAH0),
        regs.read32(EIMS),
        regs.read32(EICR)
    );
    let _ = writeln!(
        out,
        "mac gprc {} gptc {} bprc {} mprc {} nonfiltered {} crc {} ill {} errbc {} rlec {} ruc {} rfc {} roc {}",
        regs.read32(GPRC),
        regs.read32(GPTC),
        regs.read32(BPRC),
        regs.read32(MPRC),
        regs.read32(RXNFGPC),
        regs.read32(CRCERRS),
        regs.read32(ILLERRC),
        regs.read32(ERRBC),
        regs.read32(RLEC),
        regs.read32(RUC),
        regs.read32(RFC),
        regs.read32(ROC)
    );
}
