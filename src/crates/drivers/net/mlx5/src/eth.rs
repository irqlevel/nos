//! Ethernet on an MT2894 physical function. Individual data
//! queues have separate consumer counters and doorbell records. Only the
//! control task owns the EQ. Diagnostics borrow the command queue under
//! the same control lock, never the running data rings.
use alloc::sync::Arc;
use alloc::vec::Vec;
use kcore::barrier::{dma_rmb, dma_wmb};
use kcore::dma::PhysMapping;
use net::{Frame, FrameQueue, RxQueue, TxQueue};
use crate::cmd::BAR;
use crate::dma::{DmaBuf, Mem, PAGE};
use crate::hca::{self, input, Failed, Hca};
use crate::layout::{cqe, get, op, put, put32, put64, lso, refill, rss, wqe};
use crate::pci::PciIo;

const MAX_FRAME: usize = 1518;
// One pooled frame plus space to absorb the tail of a jumbo packet.
// The RQ would enter error on a short scatter list (PRM 7.4.4.3).
const RX_DATA: usize = 2048;
const RX_TAIL: usize = 8192;
const _: () = assert!(RX_DATA >= MAX_FRAME);
const LOG_EQ: u32 = 6;
const LOG_SQ: u32 = 9;
const LOG_TX_CQ: u32 = LOG_SQ;
const LOG_RQ_STRIDE: u32 = 5;
const RQ_STRIDE: usize = 1 << LOG_RQ_STRIDE;
const TX_SLOTS: usize = 1 << LOG_SQ;
const LOCAL_PORT: u32 = 1;
const REG_PAOS: u32 = 0x5006;
const EV_CQ_ERROR: u32 = 0x04;
const EV_PORT_CHANGE: u32 = 0x09;
const EV_PAGE_REQUEST: u32 = 0x0b;
const DBR_SQ: usize = 0;
const DBR_RQ: usize = 0;
const DBR_TX_CQ: usize = 64;
const DBR_RX_CQ: usize = 64;
const UAR_EQ_UPDATE: u64 = 0x48;
const UAR_BF: [usize; 2] = [0x800, 0x900];
const RX_BUDGET: usize = refill::BATCH;

struct Ring {
    buf: DmaBuf,
    num: u32,
    log: u32,
    cc: u32,
}

impl Ring {
    fn new(buf: DmaBuf, log: u32) -> Self {
        Self { buf, num: 0, log, cc: 0 }
    }

    fn entry(&self, i: u32) -> Mem<'_> {
        self.buf.slice(((i & ((1 << self.log) - 1)) as usize) * cqe::SIZE, cqe::SIZE)
    }

    fn next(&mut self) -> Option<Mem<'_>> {
        let cc = self.cc;
        if !cqe::ready(self.entry(cc).u8(cqe::OP_OWN), cc, self.log) {
            return None;
        }
        dma_rmb();
        self.cc = cc.wrapping_add(1);
        Some(self.entry(cc))
    }
}

struct Posted {
    first: Frame,
    rest: FrameQueue,
    blocks: u16,
}

pub struct Tx {
    dbr: DmaBuf,
    cq: Ring,
    sq_buf: DmaBuf,
    // At the first block of each posted WQE, until its CQE arrives.
    posted: Vec<Option<Posted>>,
    lso_bytes: usize,
    uar: Arc<PhysMapping>,
    extra_uar: Option<u32>,
    made_cq: bool,
    made_sq: bool,
    lane: usize,
    lkey: u32,
    sqn: u32,
    pc: u16,
    retired: u16,
    bf: usize,
    broken: bool,
}

mod send;

pub struct Rx {
    uar: Arc<PhysMapping>,
    lane: usize,
    last_empty_ns: u64,
    made_cq: bool,
    made_rq: bool,
    diag: Arc<crate::stats::RxStats>,
    dbr: DmaBuf,
    cq: Ring,
    rq_buf: DmaBuf,
    frames: Vec<Frame>,
    tails: Vec<DmaBuf>,
    rqn: u32,
    pc: u16,
    mac: [u8; 6],
    broken: bool,
}

impl Tx {
    pub fn flush_and_notify(&mut self, queue: &mut net::TxQueue<'_>, port: &crate::Port) {
        let prev = self.pc;
        self.flush(queue, port);
        if self.pc != prev {
            port.notify.posted(self.lane);
        }
    }
}

impl Rx {
    pub fn cq_number(&self) -> u32 { self.cq.num }

    fn prepare(&mut self, lkey: u32) {
        for slot in 0..self.frames.len() {
            let w = self.rq_buf.slice(slot * RQ_STRIDE, RQ_STRIDE);
            w.set_be32(0, RX_DATA as u32);
            w.set_be32(4, lkey);
            w.set_be64(8, self.frames[slot].data_phys());
            w.set_be32(16, RX_TAIL as u32);
            w.set_be32(20, lkey);
            let tail = &self.tails[slot / refill::NORMAL];
            w.set_be64(24, tail.dev + (slot % refill::NORMAL * RX_TAIL) as u64);
        }
        self.pc = refill::NORMAL as u16;
    }

    fn ready(&self, distance: usize) -> bool {
        let cc = self.cq.cc.wrapping_add(distance as u32);
        cqe::ready(self.cq.entry(cc).u8(cqe::OP_OWN), cc, self.cq.log)
    }

    pub fn receive(&mut self, queue: &mut RxQueue<'_>, port: &crate::Port) {
        use core::sync::atomic::Ordering::Relaxed;
        if self.broken {
            return;
        }
        let target = self.diag.depth.load(Relaxed);
        let mut batch = FrameQueue::new();
        let mut total = 0;
        for pass in 0..refill::MAX_BATCHES {
            if pass != 0 && (!self.diag.burst.load(Relaxed)
                || batch.len() + RX_BUDGET > queue.room() || !self.ready(RX_BUDGET - 1))
            {
                break;
            }
            let taken = self.harvest(port, queue, &mut batch, target, pass != 0);
            total += taken;
            if self.broken || taken < RX_BUDGET { break; }
        }
        queue.deliver(&mut batch);
        if self.broken { return; }
        if port.notify.lane(self.lane).parked.load(core::sync::atomic::Ordering::Acquire) {
            if total != 0 {
                port.notify.posted(self.lane);
            } else if let Some(word) = port.notify.arm[self.lane].claim(self.cq.cc) {
                // PRM 7.12.2: notify on any completion. Publish the arm
                // record before the atomic two-dword UAR doorbell.
                self.dbr.set_be32(DBR_RX_CQ + 4, word);
                dma_wmb();
                self.uar.region().write64(0x20, crate::idle::cq_doorbell(word, self.cq.num));
                port.notify.arms.fetch_add(1, Relaxed);
                if self.ready(0) {
                    kcore::softirq::raise(net::device::RX_TYPES[self.lane]);
                }
            }
        }
        if total >= 8 {
            kcore::softirq::raise(net::device::RX_TYPES[self.lane]);
        }
    }

    fn harvest(&mut self, port: &crate::Port, queue: &RxQueue<'_>, batch: &mut FrameQueue, target: usize, extra: bool) -> usize {
        use core::sync::atomic::Ordering::Relaxed;
        let first = self.cq.cc;
        let capacity = self.frames.len();
        let previous = batch.len();
        let time_acks = queue.time_acks();
        let empty = self.last_empty_ns;
        let mut seen = [0u64; RX_BUDGET];
        let mut lengths = [0u16; RX_BUDGET];
        let mut verified = [false; RX_BUDGET];
        let check = port.rx_checksum.load(core::sync::atomic::Ordering::Relaxed);
        let mut count = 0;
        // Check the ownership bit and the full 16-bit sequence before
        // touching each packet. Overlap the first cache misses of a burst.
        for length in &mut lengths {
            // Bracket the owner-bit check. A full pass has no new
            // empty observation, including across successive harvests.
            let check_ns = if time_acks { kcore::time::boot_time_ns() } else { 0 };
            let Some(e) = self.cq.next() else {
                self.last_empty_ns = check_ns;
                break;
            };
            let counter = e.be16(cqe::WQE_COUNTER);
            let expected = (first as u16).wrapping_add(count as u16);
            let op = e.u8(cqe::OP_OWN) >> 4;
            if op != cqe::OP_RESP_SEND || counter != expected {
                alarm!("mlx5: RX CQ opcode {op:#x}, counter {counter}, expected {expected}, syndrome {:#x}/{:#x}",
                    e.u8(cqe::ERR_SYNDROME), e.u8(cqe::ERR_VENDOR));
                self.broken = true;
                break;
            }
            let len = e.be32(cqe::BYTE_CNT);
            count += 1;
            if (14..=MAX_FRAME as u32).contains(&len) {
                self.frames[refill::slot(u32::from(counter), capacity)].prefetch_rx();
                *length = len as u16;
                // Ethernet plus maximal IPv4 and TCP headers fit in 134 bytes.
                if time_acks && len <= 134 {
                    seen[count - 1] = kcore::time::boot_time_ns();
                }
                if check && len >= 14 + 20 + 20 + 256 {
                    verified[count - 1] = cqe::tcp_verified(e.be32(cqe::HEADERS),
                        e.u8(cqe::LRO_COUNT), e.u8(cqe::OP_OWN));
                }
            }
        }
        // The RQ producer is independent of the next slot to recycle.
        // On an increase, even an empty poll can publish initialized slots.
        let post = refill::producer(self.pc, self.cq.cc, target);
        if self.cq.cc == first && self.pc == post { return 0; }
        let mut spares = [const { None }; RX_BUDGET];
        let available = queue.recycled(&mut spares[..count]);
        let mut fresh_frames = spares[..available].iter_mut().filter_map(Option::take);
        let mut misses = 0;
        let mut checked = 0;
        for (i, &length) in lengths[..count].iter().enumerate() {
            if length == 0 {
                continue;
            }
            let len = usize::from(length);
            let slot = refill::slot(first.wrapping_add(i as u32), capacity);
            // next() has acquired the completion. Leave a rejected slot
            // intact, including on allocation failure, ready for repost.
            let frame = &mut self.frames[slot];
            let dst = &frame.data_raw_mut(len)[..6];
            if dst != self.mac && dst != [0xff; 6] {
                continue;
            }
            if let Some(fresh) = fresh_frames.next().or_else(|| Frame::alloc_rx(RX_DATA)) {
                let w = self.rq_buf.slice(slot * RQ_STRIDE, RQ_STRIDE);
                w.set_be64(8, fresh.data_phys());
                let mut packet = core::mem::replace(frame, fresh);
                packet.set_len(len);
                if seen[i] != 0 {
                    packet.mark_rx_time(seen[i], empty);
                } else if verified[i] {
                    packet.mark_tcp_verified();
                    checked += 1;
                }
                batch.push(packet);
            } else {
                misses += 1;
            }
        }
        let s = &self.diag;
        let lane = &s.lanes[self.lane];
        if self.cq.cc != first {
            dma_wmb();
            self.dbr.set_be32(DBR_RX_CQ, self.cq.cc & 0x00ff_ffff);
        }
        if self.pc != post && !self.broken {
            // Publish all replacement addresses before the NIC can
            // consume more credits. Never move a doorbell backwards.
            dma_wmb();
            self.pc = post;
            self.dbr.set_be32(DBR_RQ, u32::from(post));
        }
        lane.posted.store(usize::from(self.pc.wrapping_sub(self.cq.cc as u16)), Relaxed);
        if count == 0 { return 0; }
        let rejected = count - (batch.len() - previous) - misses;
        if extra {
            lane.extra.store(lane.extra.load(Relaxed).wrapping_add(1), Relaxed);
        }
        lane.frames.store(lane.frames.load(Relaxed).wrapping_add(count as u64), Relaxed);
        lane.passes.store(lane.passes.load(Relaxed).wrapping_add(1), Relaxed);
        lane.cpu.store(kcore::cpu::id() as usize, Relaxed);
        if count == RX_BUDGET {
            lane.full.store(lane.full.load(Relaxed).wrapping_add(1), Relaxed);
        }
        if checked > 0 {
            port.rx_verified.fetch_add(checked, Relaxed);
        }
        if rejected != 0 {
            s.rejected.fetch_add(rejected as u64, Relaxed);
        }
        if misses != 0 {
            s.no_frame.fetch_add(misses as u64, Relaxed);
        }
        count
    }
}

pub struct Events {
    pub rss: Option<Steering>,
    eq: Ring,
    pub link: bool,
    pub counter: Option<u8>,
    pub diag: Arc<crate::stats::RxStats>,
}

impl Events {
    fn refresh(&mut self, h: &mut Hca, pci: &mut PciIo) -> Result<(), Failed> {
        let mut i = input(op::ACCESS_REG, 1, 0x20);
        put(&mut i, 0x08, 15, 0, REG_PAOS);
        put(&mut i, 0x10, 23, 16, LOCAL_PORT);
        let mut o = [0; 0x20];
        h.exec(pci, &i, &mut o)?;
        self.link = get(&o, 0x10, 3, 0) == 1;
        Ok(())
    }

    pub fn poll(&mut self, h: &mut Hca, pci: &mut PciIo, irq: Option<&crate::irq::Notify>) {
        // Link setup also drains this EQ, before PCI interrupts exist.
        let fired = irq.is_some_and(|n| n.eq_pending.swap(false, core::sync::atomic::Ordering::Acquire));
        let mut pages = false;
        let mut port = false;
        let first = self.eq.cc;
        for _ in 0..(1 << LOG_EQ) {
            let e = self.eq.entry(self.eq.cc);
            if !cqe::eqe_ready(e.u8(0x3f), self.eq.cc, LOG_EQ) {
                break;
            }
            dma_rmb();
            match u32::from(e.u8(1)) {
                // Completion EQE, CQN at byte 0x38. Other events are
                // never interpreted as CQ sequence acknowledgements.
                0 => if let Some(n) = irq { n.complete(e.be32(0x38) & 0x00ff_ffff); },
                EV_PAGE_REQUEST => pages = true,
                EV_PORT_CHANGE => port = true,
                EV_CQ_ERROR => alarm!("mlx5: CQ {:#x} syndrome {:#x}", e.be32(0x20) & 0x00ff_ffff, e.u8(0x2b)),
                _ => {}
            }
            self.eq.cc = self.eq.cc.wrapping_add(1);
        }
        let arm = irq.is_some_and(|n| n.vector().is_some());
        if first != self.eq.cc || (arm && fired) {
            let v = (self.eq.num << 24) | (self.eq.cc & 0x00ff_ffff);
            dma_wmb();
            let off = if arm { 0x40 } else { UAR_EQ_UPDATE };
            if pci.mem_write32(BAR, h.uar_off + off, v.to_be()).is_err() {
                if let Some(n) = irq { n.enabled.store(false, core::sync::atomic::Ordering::Release); }
                alarm!("mlx5: EQ doorbell failed");
            }
        }
        if pages {
            hca::page_request(h, pci);
        }
        if port && self.refresh(h, pci).is_ok() {
            say!("mlx5: link {}", if self.link { "up" } else { "down" });
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum RssMode {
    Tuple,
    Ports,
    Source,
    Service,
}

/// Created after registration, under the firmware lock. These
/// objects live with the HCA until quiesce. Keep each successful ID
/// even if a later command is refused so a retry never leaks an object.
pub struct Steering {
    ft: u32,
    queues: [u32; rss::LANES],
    table: Option<u32>,
    tirs: [Option<u32>; 4],
    group: Option<u32>,
    pub active: Option<RssMode>,
}

impl Steering {
    pub fn switch(&mut self, h: &mut Hca, pci: &mut PciIo, mode: Option<RssMode>) -> Result<(), crate::cmd::Error> {
        if self.active == mode {
            return Ok(());
        }
        let mut o = [0; 16];
        if let Some(mode) = mode {
            let group = match self.group {
                Some(g) => g,
                None => {
                    h.try_exec(pci, &rss::group(self.ft), &mut o)?;
                    *self.group.insert(get(&o, 0x08, 23, 0))
                }
            };
            let table = match self.table {
                Some(t) => t,
                None => {
                    h.try_exec(pci, &rss::rqt(self.queues), &mut o)?;
                    *self.table.insert(get(&o, 0x08, 23, 0))
                }
            };
            let selected = &mut self.tirs[mode as usize];
            let tir = match *selected {
                Some(t) => t,
                None => {
                    let request = match mode {
                        RssMode::Ports | RssMode::Source => rss::ports(h.td, table, mode == RssMode::Source),
                        RssMode::Service | RssMode::Tuple => {
                            let mut key = [0; rss::KEY];
                            if !kcore::random::fill_random(&mut key) { key.fill(0x6d); }
                            if mode == RssMode::Service {
                                rss::service(h.td, table, key)
                            } else {
                                rss::balanced(h.td, table, key)
                            }
                        }
                    };
                    h.try_exec(pci, &request, &mut o)?;
                    *selected.insert(get(&o, 0x08, 23, 0))
                }
            };
            h.try_exec(pci, &rss::enable(self.ft, group, tir), &mut o)?;
        } else {
            h.try_exec(pci, &rss::disable(self.ft), &mut o)?;
        }
        self.active = mode;
        Ok(())
    }
}

pub struct Eth {
    pub mac: [u8; 6],
    pub tx: Vec<Tx>,
    pub rx: Vec<Rx>,
    pub events: Events,
    tis: u32,
    tir: u32,
    ft: u32,
    fg: u32,
    made: Objects,
}

/// Reserve the whole set before publishing a DMA address. Each jumbo
/// tail is private to one WQE. Split the allocation into 8 MiB runs.
struct ReceiveMemory {
    dbr: DmaBuf,
    cq: DmaBuf,
    rq_buf: DmaBuf,
    frames: Vec<Frame>,
    tails: Vec<DmaBuf>,
}

fn reserve(pci: &mut PciIo, log: u32, lanes: usize) -> Result<Vec<ReceiveMemory>, Failed> {
    let slots = 1usize << log;
    let mut queues = Vec::new();
    queues.try_reserve_exact(lanes).map_err(|_| Failed)?;
    for _ in 0..lanes {
        let [dbr, cq, rq_buf] = DmaBuf::all(pci, [PAGE, 64 << log, RQ_STRIDE << log]).map_err(|_| Failed)?;
        let mut tails = Vec::new();
        tails.try_reserve_exact(slots / refill::NORMAL).map_err(|_| Failed)?;
        for _ in 0..slots / refill::NORMAL {
            tails.push(DmaBuf::new(pci, refill::NORMAL * RX_TAIL).map_err(|_| Failed)?);
        }
        let mut frames = Vec::new();
        frames.try_reserve_exact(slots).map_err(|_| Failed)?;
        let node = kcore::numa::phys_node(cq.dev);
        for _ in 0..slots {
            frames.push(Frame::alloc_rx_on(RX_DATA, node).ok_or(Failed)?);
        }
        queues.push(ReceiveMemory { dbr, cq, rq_buf, frames, tails });
    }
    Ok(queues)
}

pub fn open(h: &mut Hca, pci: &mut PciIo, request_rss: bool, multi_tx: bool, deep: bool) -> Result<Eth, Failed> {
    let mut retry = request_rss || multi_tx || deep;
    let result = open_once(h, pci, request_rss, multi_tx, deep, &mut retry);
    if result.is_err() && retry && !h.cmdq.stuck() {
        alarm!("mlx5: optional queues unavailable, retrying with one normal queue pair");
        return open_once(h, pci, false, false, false, &mut retry);
    }
    result
}

// Retry only if no hardware object can still refer to the first set
// of rings. Unpublished allocation failures need no firmware teardown.
fn open_once(h: &mut Hca, pci: &mut PciIo, request_rss: bool, multi_tx: bool, deep: bool,
             retry: &mut bool) -> Result<Eth, Failed> {
    let max_log = h.caps.log_max_cq_sz.min(h.caps.log_max_wq_sz);
    if !h.caps.nic_flow_table || !h.caps.ft_support || h.caps.log_max_eq_sz < LOG_EQ || max_log < refill::NORMAL_LOG {
        alarm!("mlx5: insufficient queue or steering capabilities");
        return Err(Failed);
    }
    let uar = pci.tx_uar().ok_or(Failed)?;
    let [tx_db, eq, tx_cq, sq_buf] = buffers(pci)?;
    let mut tx = Vec::new();
    let lanes = if multi_tx { net::device::TX_LANES } else { 1 };
    tx.try_reserve_exact(lanes).map_err(|_| Failed)?;
    let sq_addr = sq_buf.dev;
    let mut first = Some([tx_db, tx_cq, sq_buf]);
    for lane in 0..lanes {
        let [dbr, cq, sq_buf] = match first.take() {
            Some(buffers) => buffers,
            None => DmaBuf::all(pci, [PAGE, 64 << LOG_TX_CQ, TX_SLOTS * wqe::WQEBB])
                .map_err(|(i, error)| {
                    alarm!("mlx5: TX lane {lane} DMA buffer {i} failed: {error:?}");
                    Failed
                })?,
        };
        let mut posted = Vec::new();
        posted.try_reserve_exact(TX_SLOTS).map_err(|_| {
            alarm!("mlx5: cannot allocate TX ring shadow");
            Failed
        })?;
        posted.resize_with(TX_SLOTS, || None);
        tx.push(Tx {
            dbr, cq: Ring::new(cq, LOG_TX_CQ), sq_buf, posted, uar: uar.clone(),
            lane, made_cq: false, made_sq: false, extra_uar: None,
            lso_bytes: h.caps.lso_bytes, lkey: h.lkey, sqn: 0, pc: 0, retired: 0, bf: 0, broken: false,
        });
    }
    let lanes = if request_rss && h.caps.rss { rss::LANES } else { 1 };
    let mut log = if deep && max_log >= refill::DEEP_LOG { refill::DEEP_LOG } else { refill::NORMAL_LOG };
    let buffers = loop {
        if let Ok(queues) = reserve(pci, log, lanes) { break queues; }
        if log > refill::NORMAL_LOG {
            log = refill::NORMAL_LOG;
        } else if lanes > 1 {
            break reserve(pci, log, 1)?;
        } else {
            alarm!("mlx5: cannot allocate primary receive ring");
            return Err(Failed);
        }
    };
    if deep && log != refill::DEEP_LOG {
        alarm!("mlx5: deep rings unavailable, keeping normal RX depth");
    }
    if request_rss && buffers.len() != rss::LANES {
        alarm!("mlx5: cannot reserve RSS queues (capability {}), keeping one", h.caps.rss);
    }
    let first = &buffers[0];
    let diag = Arc::new(crate::stats::RxStats::new(&first.frames, first.cq.dev, first.rq_buf.dev, sq_addr));
    let mut rx = Vec::new();
    rx.try_reserve_exact(buffers.len()).map_err(|_| Failed)?;
    for (lane, b) in buffers.into_iter().enumerate() {
        rx.push(Rx {
            uar: uar.clone(), dbr: b.dbr, cq: Ring::new(b.cq, log), rq_buf: b.rq_buf, frames: b.frames, tails: b.tails,
            rqn: 0, pc: 0, mac: [0; 6], broken: false, diag: diag.clone(),
            lane, last_empty_ns: 0, made_cq: false, made_rq: false,
        });
    }
    for r in &rx {
        diag.lanes[r.lane].posted.store(refill::NORMAL, core::sync::atomic::Ordering::Relaxed);
        let local = r.frames.iter().filter(|f| kcore::numa::phys_node(f.data_phys()) == diag.cq_node).count();
        diag.lanes[r.lane].initial_local.store(local, core::sync::atomic::Ordering::Relaxed);
    }
    let mut e = Eth {
        mac: [0; 6],
        tx,
        rx,
        events: Events { eq: Ring::new(eq, LOG_EQ), link: false, counter: None, diag, rss: None },
        tis: 0, tir: 0, ft: 0, fg: 0, made: Objects::default(),
    };
    if bring_up(&mut e, h, pci).is_err() {
        *retry &= close(e, h, pci);
        return Err(Failed);
    }
    for rx in &mut e.rx { rx.mac = e.mac; }
    for _ in 0..50 {
        if e.events.refresh(h, pci).is_err() || e.events.link {
            break;
        }
        crate::stall(core::time::Duration::from_millis(100));
        e.events.poll(h, pci, None);
    }
    Ok(e)
}

/// A MAC address, printed the usual way.
pub struct Mac(pub [u8; 6]);

impl core::fmt::Display for Mac {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        let m = self.0;
        write!(f, "{:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}", m[0], m[1], m[2], m[3], m[4], m[5])
    }
}

/// Which device objects exist, for `close`.
#[derive(Default)]
struct Objects {
    eq: bool,
    tis: bool,
    tir: bool,
    ft: bool,
    fg: bool,
    fte: bool,
    l2_entry: bool,
}

fn pas(i: &mut [u8], at: usize, b: &DmaBuf) {
    for p in 0..b.pages {
        put64(i, at + 8 * p, b.dev + (p * PAGE) as u64);
    }
}

/// The shared and first send queue DMA buffers.
const BUFFERS: [(&str, usize); 4] = [
    ("TX doorbell records", PAGE),
    ("EQ", 64 << LOG_EQ),
    ("send CQ", 64 << LOG_TX_CQ),
    ("SQ", wqe::WQEBB << LOG_SQ),
];

fn buffers(pci: &mut PciIo) -> Result<[DmaBuf; 4], Failed> {
    DmaBuf::all(pci, BUFFERS.map(|(_, n)| n)).map_err(|(i, e)| {
        let (what, bytes) = BUFFERS[i];
        alarm!("mlx5: {bytes} bytes for the {what}: {:?}; the {i} before it freed", e);
        Failed
    })
}

/// A 16-byte command with one argument dword at 08h, output's 08h 23:0.
fn create_id(h: &mut Hca, pci: &mut PciIo, i: &[u8]) -> Result<u32, Failed> {
    let mut o = [0u8; 16];
    h.exec(pci, i, &mut o)?;
    Ok(get(&o, 0x08, 23, 0))
}

fn destroy(h: &mut Hca, pci: &mut PciIo, opcode: u16, id: u32) -> bool {
    h.simple(pci, opcode, 0, &[(0x08, id)]).is_ok()
}


/// NIC RX flow table type and the TIR destination type (steering.md 2).
const FT_NIC_RX: u32 = 0x0;
const DEST_TIR: u32 = 2;
const ACTION_FWD_DEST: u32 = 0x4;

fn bring_up(e: &mut Eth, h: &mut Hca, pci: &mut PciIo) -> Result<(), Failed> {
    // The vport (stormnic-mlx5 steering.md 5): admin up, the permanent MAC, the minimum
    // inline mode.
    let o = h.simple(pci, op::QUERY_VPORT_STATE, 0, &[])?;
    let (admin, state) = (get(&o, 0x0c, 7, 4), get(&o, 0x0c, 3, 0));
    trace!("  vport: admin state {admin}, state {state}");
    if admin != 1 {
        h.simple(pci, 0x751, 0, &[(0x0c, 1 << 4)])?;
    }
    let i = input(op::QUERY_NIC_VPORT_CONTEXT, 0, 16);
    let mut o = alloc::vec![0u8; 0x10 + 0x100 + 8 * 16];
    h.exec(pci, &i, &mut o)?;
    e.mac.copy_from_slice(&o[0x106..0x10c]);
    let vport_inline = get(&o, 0x10, 26, 24);
    let vport_mtu = get(&o, 0x34, 15, 0);
    trace!("  vport: permanent MAC {}, MTU {vport_mtu}, min_wqe_inline_mode {vport_inline}", Mac(e.mac));
    if e.mac == [0; 6] {
        alarm!("mlx5: the vport has no permanent MAC address");
        return Err(Failed);
    }
    // The SQ's minimum inline mode (datapath.md 4.5): HCA_CAP says whether
    // it is L2 (0), the vport's (1) or not required (2).
    let min_inline = match h.caps.wqe_inline_mode {
        0 => 1,
        1 => vport_inline,
        _ => 0,
    };

    // Receive the permanent unicast address and broadcasts.
    let mut i = input(op::MODIFY_NIC_VPORT_CONTEXT, 0, 0x208);
    put32(&mut i, 0x0c, (1 << 2) | (1 << 4));
    put(&mut i, 0x1f0, 30, 30, 1); // promisc_mc, software keeps broadcast only
    put(&mut i, 0x1f0, 26, 24, 0);
    put(&mut i, 0x1f0, 11, 0, 1);
    // MAC layout (steering.md 5.3): 00h[15:0] = mac[47:32], 04h = mac[31:0].
    i[0x202..0x208].copy_from_slice(&e.mac);
    let mut o = [0u8; 16];
    h.exec(pci, &i, &mut o)?;
    if h.caps.vport_group_manager {
        // PRM 12.15 says a PF "must" set its L2 address; harmless if not
        // needed (steering.md 4).
        let mut i = input(0x829, 0, 0x40);
        i[0x22..0x28].copy_from_slice(&e.mac);
        e.made.l2_entry = h.try_exec(pci, &i, &mut o).is_ok();
    }

    // EQ (datapath.md 9): every EQE owned by the hardware, page requests
    // and port changes mapped. MSI-X entry zero, armed by the control task.
    for n in 0..1u32 << LOG_EQ {
        e.events.eq.entry(n).set_u8(0x3f, 1);
    }
    let mut i = input(op::CREATE_EQ, 0, 0x110 + 8 * e.events.eq.buf.pages);
    put(&mut i, 0x1c, 28, 24, LOG_EQ);
    put(&mut i, 0x1c, 23, 0, h.uar);
    put32(&mut i, 0x5c, (1 << EV_PORT_CHANGE) | (1 << EV_PAGE_REQUEST) | (1 << EV_CQ_ERROR));
    pas(&mut i, 0x110, &e.events.eq.buf);
    let mut o = [0u8; 16];
    h.exec(pci, &i, &mut o)?;
    e.events.eq.num = get(&o, 0x08, 7, 0);
    e.made.eq = true;

    // CQs (datapath.md 8.7): every CQE invalid and the hardware's.
    // No two senders may ring the same BlueFlame register concurrently.
    // Allocate and remember each page before the first fallible mapping.
    for t in e.tx.iter_mut().skip(1) {
        let id = h.alloc_id(pci, op::ALLOC_UAR)?;
        t.extra_uar = Some(id);
        t.uar = pci.uar_page(id, h.caps.log_uar_page_sz)?.1;
    }
    let transmit = e.tx.iter_mut().map(|t| {
        (&mut t.cq, LOG_TX_CQ, t.dbr.dev + DBR_TX_CQ as u64, &mut t.made_cq, t.extra_uar)
    });
    let receive = e.rx.iter_mut().map(|r| {
        let log = r.cq.log;
        (&mut r.cq, log, r.dbr.dev + DBR_RX_CQ as u64, &mut r.made_cq, None)
    });
    for (cq, log, dbr, made, page) in transmit.chain(receive) {
        for n in 0..1u32 << log {
            cq.entry(n).set_u8(cqe::OP_OWN, cqe::INIT);
        }
        let mut i = input(op::CREATE_CQ, 0, 0x110 + 8 * cq.buf.pages);
        put(&mut i, 0x1c, 28, 24, log);
        put(&mut i, 0x1c, 23, 0, page.unwrap_or(h.uar));
        put(&mut i, 0x24, 7, 0, e.events.eq.num);
        put64(&mut i, 0x48, dbr);
        pas(&mut i, 0x110, &cq.buf);
        cq.num = create_id(h, pci, &i)?;
        *made = true;
    }

    // TIS (datapath.md 6.1).
    let mut i = input(op::CREATE_TIS, 0, 0xc0);
    put(&mut i, 0x44, 23, 0, h.td);
    e.tis = create_id(h, pci, &i)?;
    e.made.tis = true;

    // SQ (datapath.md 6.4, 7.1), then RST→RDY.
    for tx in &mut e.tx {
        let mut i = input(op::CREATE_SQ, 0, 0x110 + 8 * tx.sq_buf.pages);
        put(&mut i, 0x20, 31, 31, 1); // rlkey
        put(&mut i, 0x20, 28, 28, 1); // flush_in_error_en
        put(&mut i, 0x20, 26, 24, min_inline);
        put(&mut i, 0x28, 23, 0, tx.cq.num);
        put(&mut i, 0x40, 31, 16, 1);
        put(&mut i, 0x4c, 23, 0, e.tis);
        put(&mut i, 0x50, 31, 28, 1); // cyclic
        put(&mut i, 0x58, 23, 0, h.pd);
        put(&mut i, 0x5c, 23, 0, tx.extra_uar.unwrap_or(h.uar));
        put64(&mut i, 0x60, tx.dbr.dev + DBR_SQ as u64);
        put(&mut i, 0x70, 19, 16, 6);
        put(&mut i, 0x70, 4, 0, LOG_SQ);
        pas(&mut i, 0x110, &tx.sq_buf);
        tx.sqn = create_id(h, pci, &i)?;
        tx.made_sq = true;
        let mut i = input(op::MODIFY_SQ, 0, 0x118);
        put(&mut i, 0x08, 23, 0, tx.sqn);
        put(&mut i, 0x20, 23, 20, 1);
        let mut o = [0u8; 16];
        h.exec(pci, &i, &mut o)?;
    }

    // RQ (datapath.md 6.3), its buffers posted, then RST→RDY.
    if h.caps.queue_counters {
        let mut counter = [0; 16];
        match h.try_exec(pci, &input(op::ALLOC_Q_COUNTER, 0, 16), &mut counter) {
            Ok(()) => e.events.counter = Some(counter[11]),
            Err(error) if error.refused() => say!("mlx5: RX counter unavailable: {error}"),
            Err(error) => {
                alarm!("mlx5: could not allocate RX counter: {error}");
                return Err(Failed);
            }
        }
    }
    for rx in &mut e.rx {
        let mut i = input(op::CREATE_RQ, 0, 0x110 + 8 * rx.rq_buf.pages);
        put(&mut i, 0x20, 31, 31, 1); // rlkey
        put(&mut i, 0x20, 28, 28, 1); // vlan_strip_disable: keep tags
        put(&mut i, 0x20, 18, 18, 1); // flush_in_error_en
        put(&mut i, 0x28, 23, 0, rx.cq.num);
        if let Some(id) = e.events.counter {
            put(&mut i, 0x2c, 31, 24, u32::from(id));
        }
        put(&mut i, 0x50, 31, 28, 1);
        put(&mut i, 0x58, 23, 0, h.pd);
        put64(&mut i, 0x60, rx.dbr.dev + DBR_RQ as u64);
        put(&mut i, 0x70, 19, 16, LOG_RQ_STRIDE);
        put(&mut i, 0x70, 4, 0, rx.cq.log);
        pas(&mut i, 0x110, &rx.rq_buf);
        rx.rqn = create_id(h, pci, &i)?;
        rx.made_rq = true;
        // The WQEs are written now, but the doorbell record must read 0 until
        // the RQ is RDY (datapath.md 6.5); then it hands them all over.
        rx.prepare(h.lkey);
        dma_wmb();
        let mut i = input(op::MODIFY_RQ, 0, 0x118);
        put(&mut i, 0x08, 23, 0, rx.rqn);
        put(&mut i, 0x20, 23, 20, 1);
        h.exec(pci, &i, &mut o)?;
        dma_wmb();
        rx.dbr.set_be32(DBR_RQ, u32::from(rx.pc));
    }

    // Direct TIR, own frames not looped back (datapath.md 6.2, steering.md 7).
    let mut i = input(op::CREATE_TIR, 0, 0x110);
    put(&mut i, 0x3c, 23, 0, e.rx[0].rqn);
    put(&mut i, 0x44, 23, 0, h.td);
    e.tir = create_id(h, pci, &i)?;
    e.made.tir = true;

    // NIC RX flow table, a match-all group and its entry to the TIR
    // (steering.md 2, 3.2, 8 steps 11–14).
    let mut i = input(op::CREATE_FLOW_TABLE, 0, 0x40);
    put(&mut i, 0x10, 31, 24, FT_NIC_RX);
    put(&mut i, 0x18, 7, 0, 2);
    e.ft = create_id(h, pci, &i)?;
    // Reserve entry zero for the more specific IPv4 TCP rule. Install
    // the direct catch-all first, so RSS setup can safely fail.
    if e.rx.len() == rss::LANES {
        e.events.rss = Some(Steering {
            ft: e.ft, queues: core::array::from_fn(|i| e.rx[i].rqn),
            table: None, tirs: [None; 4], group: None, active: None,
        });
    }
    e.made.ft = true;
    let mut i = input(op::CREATE_FLOW_GROUP, 0, 0x400);
    put(&mut i, 0x10, 31, 24, FT_NIC_RX);
    put(&mut i, 0x14, 23, 0, e.ft);
    let fallback = u32::from(e.events.rss.is_some());
    put32(&mut i, 0x1c, fallback);
    put32(&mut i, 0x24, fallback);
    e.fg = create_id(h, pci, &i)?;
    e.made.fg = true;
    let mut i = input(op::SET_FLOW_TABLE_ENTRY, 0, 0x348);
    put(&mut i, 0x10, 31, 24, FT_NIC_RX);
    put(&mut i, 0x14, 23, 0, e.ft);
    put32(&mut i, 0x20, fallback);
    put32(&mut i, 0x44, e.fg);
    put(&mut i, 0x4c, 15, 0, ACTION_FWD_DEST);
    put(&mut i, 0x50, 23, 0, 1);
    put(&mut i, 0x340, 31, 24, DEST_TIR);
    put(&mut i, 0x340, 23, 0, e.tir);
    h.exec(pci, &i, &mut o)?;
    e.made.fte = true;
    if h.caps.modify_root {
        let mut i = input(op::SET_FLOW_TABLE_ROOT, 0, 0x40);
        put(&mut i, 0x10, 31, 24, FT_NIC_RX);
        put(&mut i, 0x14, 23, 0, e.ft);
        h.exec(pci, &i, &mut o)?;
    }
    trace!(
        "  data path: EQ {} CQs {}/{} TIS {} SQ {} RQ {} TIR {} flow table {} group {}, inline mode {min_inline}",
        e.events.eq.num, e.tx[0].cq.num, e.rx[0].cq.num, e.tis, e.tx[0].sqn, e.rx[0].rqn, e.tir, e.ft, e.fg
    );


    // Preserve the port's negotiated link settings. Only request admin up.
    let mut i = input(op::ACCESS_REG, 0, 0x20);
    put(&mut i, 0x08, 15, 0, REG_PAOS);
    put(&mut i, 0x10, 23, 16, LOCAL_PORT);
    put(&mut i, 0x10, 11, 8, 1);
    put(&mut i, 0x14, 31, 31, 1);
    let mut o = [0; 0x20];
    h.exec(pci, &i, &mut o)
}

/// Destroy the data path's objects (steering.md 8, teardown) and free its
/// memory. Memory of an object the device would not destroy is kept.
pub fn close(e: Eth, h: &mut Hca, pci: &mut PciIo) -> bool {
    let m = &e.made;
    let mut ok = !h.cmdq.stuck();
    if m.fte {
        let mut i = input(op::DELETE_FLOW_TABLE_ENTRY, 0, 0x40);
        put(&mut i, 0x10, 31, 24, FT_NIC_RX);
        put(&mut i, 0x14, 23, 0, e.ft);
        put32(&mut i, 0x20, u32::from(e.events.rss.is_some()));
        let mut o = [0u8; 16];
        ok &= h.exec(pci, &i, &mut o).is_ok();
    }
    if m.fg {
        let mut i = input(op::DESTROY_FLOW_GROUP, 0, 0x40);
        put(&mut i, 0x10, 31, 24, FT_NIC_RX);
        put(&mut i, 0x14, 23, 0, e.ft);
        put32(&mut i, 0x18, e.fg);
        let mut o = [0u8; 16];
        ok &= h.exec(pci, &i, &mut o).is_ok();
    }
    if m.ft {
        let mut i = input(op::DESTROY_FLOW_TABLE, 0, 0x40);
        put(&mut i, 0x10, 31, 24, FT_NIC_RX);
        put(&mut i, 0x14, 23, 0, e.ft);
        let mut o = [0u8; 16];
        ok &= h.exec(pci, &i, &mut o).is_ok();
    }
    if m.tir {
        ok &= destroy(h, pci, op::DESTROY_TIR, e.tir);
    }
    let mut rq_gone = true;
    for rx in &e.rx {
        if rx.made_rq {
            rq_gone &= destroy(h, pci, op::DESTROY_RQ, rx.rqn);
        }
    }
    ok &= rq_gone;
    if rq_gone {
        if let Some(id) = e.events.counter {
            ok &= destroy(h, pci, op::DEALLOC_Q_COUNTER, u32::from(id));
        }
    }
    for tx in &e.tx {
        if tx.made_sq {
            ok &= destroy(h, pci, op::DESTROY_SQ, tx.sqn);
        }
    }
    if m.tis {
        ok &= destroy(h, pci, op::DESTROY_TIS, e.tis);
    }
    for rx in &e.rx {
        if rx.made_cq {
            ok &= destroy(h, pci, op::DESTROY_CQ, rx.cq.num);
        }
    }
    for tx in &e.tx {
        if tx.made_cq {
            ok &= destroy(h, pci, op::DESTROY_CQ, tx.cq.num);
        }
        if let Some(id) = tx.extra_uar {
            ok &= h.simple(pci, op::DEALLOC_UAR, 0, &[(0x08, id)]).is_ok();
        }
    }
    if m.eq {
        ok &= destroy(h, pci, op::DESTROY_EQ, e.events.eq.num);
    }
    if m.l2_entry {
        let _ = h.simple(pci, 0x82b, 0, &[]);
    }
    if !ok {
        alarm!("mlx5: DMA ownership unresolved, retaining the data path");
        core::mem::forget(e);
    }
    ok
}
