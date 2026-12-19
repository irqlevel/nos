//! Single-queue Ethernet on an MT2894 physical function. The two data
//! queues have separate consumer counters and doorbell records. Only the
//! control task owns the EQ and issues commands after bring-up.
use alloc::sync::Arc;
use kcore::barrier::{dma_rmb, dma_wmb};
use kcore::dma::PhysMapping;
use net::{Frame, RxQueue, TxQueue};
use crate::cmd::BAR;
use crate::dma::{DmaBuf, Mem, PAGE};
use crate::hca::{self, input, Failed, Hca};
use crate::layout::{cqe, get, op, put, put32, put64, wqe};
use crate::pci::PciIo;

const MAX_FRAME: usize = 1518;
// Keep even a jumbo packet from throwing the receive queue into error.
const RX_BUF: usize = 10 * 1024;
const TX_BUF: usize = 2048;
const LOG_EQ: u32 = 6;
const LOG_SQ: u32 = 6;
const LOG_TX_CQ: u32 = 6;
const LOG_RQ: u32 = 8;
const LOG_RX_CQ: u32 = 8;
const LOG_RQ_STRIDE: u32 = 4;
const TX_SLOTS: usize = 1 << LOG_SQ;
const RX_SLOTS: usize = 1 << LOG_RQ;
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
const RX_BUDGET: usize = 64;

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

pub struct Tx {
    dbr: DmaBuf,
    cq: Ring,
    sq_buf: DmaBuf,
    tx_bufs: DmaBuf,
    uar: Arc<PhysMapping>,
    lkey: u32,
    sqn: u32,
    pc: u16,
    retired: u16,
    sizes: [u16; TX_SLOTS],
    bf: usize,
    broken: bool,
}

impl Tx {
    pub fn flush(&mut self, queue: &mut TxQueue<'_>) {
        let first = self.cq.cc;
        while self.retired != self.pc && !self.broken {
            let Some(e) = self.cq.next() else { break };
            let counter = e.be16(cqe::WQE_COUNTER);
            let op = e.u8(cqe::OP_OWN) >> 4;
            if op != cqe::OP_REQ || self.retired != counter {
                alarm!("mlx5: TX CQ opcode {op:#x}, counter {counter}, expected {}, syndrome {:#x}/{:#x}",
                    self.retired, e.u8(cqe::ERR_SYNDROME), e.u8(cqe::ERR_VENDOR));
                self.broken = true;
                break;
            }
            self.retired = self.retired.wrapping_add(self.sizes[usize::from(counter) % TX_SLOTS]);
        }
        if first != self.cq.cc {
            dma_wmb();
            self.dbr.set_be32(DBR_TX_CQ, self.cq.cc & 0x00ff_ffff);
        }
        while !self.broken && usize::from(self.pc.wrapping_sub(self.retired)) + wqe::MAX / wqe::WQEBB <= TX_SLOTS {
            let Some(frame) = queue.dequeue() else { break };
            let bytes = frame.bytes();
            if (14..=MAX_FRAME).contains(&bytes.len()) {
                let slot = usize::from(self.pc) % TX_SLOTS;
                let b = self.tx_bufs.slice(slot * TX_BUF, TX_BUF);
                b.write(0, bytes);
                let mut w = [0u8; wqe::MAX];
                let count = wqe::send(&mut w, self.pc, self.sqn, bytes, self.lkey, b.dev);
                for block in 0..count {
                    let at = (slot + block) % TX_SLOTS;
                    self.sq_buf.write(at * wqe::WQEBB, &w[block * wqe::WQEBB..(block + 1) * wqe::WQEBB]);
                }
                self.sizes[slot] = count as u16;
                self.pc = self.pc.wrapping_add(count as u16);
                dma_wmb();
                self.dbr.set_be32(DBR_SQ, u32::from(self.pc));
                self.dbr.set_be32(DBR_SQ + 4, u32::from(self.pc));
                dma_wmb();
                let db = u64::from_le_bytes(w[..8].try_into().unwrap());
                self.uar.region().write64(UAR_BF[self.bf], db);
                self.bf ^= 1;
            }
            // TX is a copy. Only our private slot stays with the device.
            queue.done(frame);
        }
    }
}

pub struct Rx {
    dbr: DmaBuf,
    cq: Ring,
    rq_buf: DmaBuf,
    rx_bufs: DmaBuf,
    rqn: u32,
    pc: u16,
    mac: [u8; 6],
    broken: bool,
}

impl Rx {
    fn prepare(&mut self, lkey: u32) {
        for slot in 0..RX_SLOTS {
            let w = self.rq_buf.slice(slot * 16, 16);
            w.set_be32(0, RX_BUF as u32);
            w.set_be32(4, lkey);
            w.set_be64(8, self.rx_bufs.dev + (slot * RX_BUF) as u64);
        }
        self.pc = RX_SLOTS as u16;
    }

    pub fn receive(&mut self, queue: &mut RxQueue<'_>) {
        if self.broken {
            return;
        }
        let first = self.cq.cc;
        for _ in 0..RX_BUDGET {
            let Some(e) = self.cq.next() else { break };
            let counter = e.be16(cqe::WQE_COUNTER);
            let expected = self.pc.wrapping_sub(RX_SLOTS as u16);
            let op = e.u8(cqe::OP_OWN) >> 4;
            if op != cqe::OP_RESP_SEND || counter != expected {
                alarm!("mlx5: RX CQ opcode {op:#x}, counter {counter}, expected {expected}, syndrome {:#x}/{:#x}",
                    e.u8(cqe::ERR_SYNDROME), e.u8(cqe::ERR_VENDOR));
                self.broken = true;
                break;
            }
            let len = e.be32(cqe::BYTE_CNT) as usize;
            let slot = usize::from(counter) % RX_SLOTS;
            self.pc = self.pc.wrapping_add(1);
            if !(14..=MAX_FRAME).contains(&len) {
                continue;
            }
            let b = self.rx_bufs.slice(slot * RX_BUF, len);
            let mut dst = [0u8; 6];
            b.read(0, &mut dst);
            if dst != self.mac && dst != [0xff; 6] {
                continue;
            }
            if let Some(mut f) = Frame::alloc_rx(len) {
                b.read(0, f.data_raw_mut(len));
                f.set_len(len);
                queue.enqueue(f);
            }
        }
        if self.cq.cc != first {
            dma_wmb();
            self.dbr.set_be32(DBR_RX_CQ, self.cq.cc & 0x00ff_ffff);
            // Cyclic RQ. The same addresses and LKey stay in each WQE.
            dma_wmb();
            self.dbr.set_be32(DBR_RQ, u32::from(self.pc));
        }
        if self.cq.cc.wrapping_sub(first) == RX_BUDGET as u32 {
            kcore::softirq::raise(net::device::RX_TYPES[0]);
        }
    }
}

pub struct Events {
    eq: Ring,
    pub link: bool,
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

    pub fn poll(&mut self, h: &mut Hca, pci: &mut PciIo) {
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
                EV_PAGE_REQUEST => pages = true,
                EV_PORT_CHANGE => port = true,
                EV_CQ_ERROR => alarm!("mlx5: CQ {:#x} syndrome {:#x}", e.be32(0x20) & 0x00ff_ffff, e.u8(0x2b)),
                _ => {}
            }
            self.eq.cc = self.eq.cc.wrapping_add(1);
        }
        if first != self.eq.cc {
            let v = (self.eq.num << 24) | (self.eq.cc & 0x00ff_ffff);
            dma_wmb();
            if pci.mem_write32(BAR, h.uar_off + UAR_EQ_UPDATE, v.to_be()).is_err() {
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

pub struct Eth {
    pub mac: [u8; 6],
    pub tx: Tx,
    pub rx: Rx,
    pub events: Events,
    tis: u32,
    tir: u32,
    ft: u32,
    fg: u32,
    made: Objects,
}

pub fn open(h: &mut Hca, pci: &mut PciIo) -> Result<Eth, Failed> {
    if !h.caps.nic_flow_table || !h.caps.ft_support || h.caps.log_max_eq_sz < LOG_EQ
        || h.caps.log_max_cq_sz < LOG_RX_CQ || h.caps.log_max_wq_sz < LOG_RQ
    {
        alarm!("mlx5: insufficient queue or steering capabilities");
        return Err(Failed);
    }
    let uar = pci.tx_uar().ok_or(Failed)?;
    let [tx_db, rx_db, eq, tx_cq, rx_cq, sq_buf, tx_bufs, rq_buf, rx_bufs] = buffers(pci)?;
    let mut e = Eth {
        mac: [0; 6],
        tx: Tx {
            dbr: tx_db, cq: Ring::new(tx_cq, LOG_TX_CQ), sq_buf, tx_bufs, uar,
            lkey: h.lkey, sqn: 0, pc: 0, retired: 0, sizes: [0; TX_SLOTS], bf: 0, broken: false,
        },
        rx: Rx {
            dbr: rx_db, cq: Ring::new(rx_cq, LOG_RX_CQ), rq_buf, rx_bufs, rqn: 0,
            pc: 0, mac: [0; 6], broken: false,
        },
        events: Events { eq: Ring::new(eq, LOG_EQ), link: false },
        tis: 0, tir: 0, ft: 0, fg: 0, made: Objects::default(),
    };
    if bring_up(&mut e, h, pci).is_err() {
        close(e, h, pci);
        return Err(Failed);
    }
    e.rx.mac = e.mac;
    for _ in 0..50 {
        if e.events.refresh(h, pci).is_err() || e.events.link {
            break;
        }
        crate::stall(core::time::Duration::from_millis(100));
        e.events.poll(h, pci);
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
    tx_cq: bool,
    rx_cq: bool,
    tis: bool,
    sq: bool,
    rq: bool,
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

/// The data path's DMA memory, all or none (#22): what each is, and its size.
const BUFFERS: [(&str, usize); 9] = [
    ("TX doorbell records", PAGE),
    ("RX doorbell records", PAGE),
    ("EQ", 64 << LOG_EQ),
    ("send CQ", 64 << LOG_TX_CQ),
    ("receive CQ", 64 << LOG_RX_CQ),
    ("SQ", wqe::WQEBB << LOG_SQ),
    ("send buffers", TX_SLOTS * TX_BUF),
    ("RQ", 16 << LOG_RQ),
    ("receive buffers", RX_BUF << LOG_RQ),
];

fn buffers(pci: &mut PciIo) -> Result<[DmaBuf; 9], Failed> {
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
    // and port changes mapped, never armed.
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
    for (cq, log, dbr, made) in [
        (&mut e.tx.cq, LOG_TX_CQ, e.tx.dbr.dev + DBR_TX_CQ as u64, &mut e.made.tx_cq),
        (&mut e.rx.cq, LOG_RX_CQ, e.rx.dbr.dev + DBR_RX_CQ as u64, &mut e.made.rx_cq),
    ] {
        for n in 0..1u32 << log {
            cq.entry(n).set_u8(cqe::OP_OWN, cqe::INIT);
        }
        let mut i = input(op::CREATE_CQ, 0, 0x110 + 8 * cq.buf.pages);
        put(&mut i, 0x1c, 28, 24, log);
        put(&mut i, 0x1c, 23, 0, h.uar);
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
    let mut i = input(op::CREATE_SQ, 0, 0x110 + 8 * e.tx.sq_buf.pages);
    put(&mut i, 0x20, 31, 31, 1); // rlkey
    put(&mut i, 0x20, 28, 28, 1); // flush_in_error_en
    put(&mut i, 0x20, 26, 24, min_inline);
    put(&mut i, 0x28, 23, 0, e.tx.cq.num);
    put(&mut i, 0x40, 31, 16, 1);
    put(&mut i, 0x4c, 23, 0, e.tis);
    put(&mut i, 0x50, 31, 28, 1); // cyclic
    put(&mut i, 0x58, 23, 0, h.pd);
    put(&mut i, 0x5c, 23, 0, h.uar);
    put64(&mut i, 0x60, e.tx.dbr.dev + DBR_SQ as u64);
    put(&mut i, 0x70, 19, 16, 6);
    put(&mut i, 0x70, 4, 0, LOG_SQ);
    pas(&mut i, 0x110, &e.tx.sq_buf);
    e.tx.sqn = create_id(h, pci, &i)?;
    e.made.sq = true;
    let mut i = input(op::MODIFY_SQ, 0, 0x118);
    put(&mut i, 0x08, 23, 0, e.tx.sqn);
    put(&mut i, 0x20, 23, 20, 1);
    let mut o = [0u8; 16];
    h.exec(pci, &i, &mut o)?;

    // RQ (datapath.md 6.3), its buffers posted, then RST→RDY.
    let mut i = input(op::CREATE_RQ, 0, 0x110 + 8 * e.rx.rq_buf.pages);
    put(&mut i, 0x20, 31, 31, 1); // rlkey
    put(&mut i, 0x20, 28, 28, 1); // vlan_strip_disable: keep tags
    put(&mut i, 0x20, 18, 18, 1); // flush_in_error_en
    put(&mut i, 0x28, 23, 0, e.rx.cq.num);
    put(&mut i, 0x50, 31, 28, 1);
    put(&mut i, 0x58, 23, 0, h.pd);
    put64(&mut i, 0x60, e.rx.dbr.dev + DBR_RQ as u64);
    put(&mut i, 0x70, 19, 16, LOG_RQ_STRIDE);
    put(&mut i, 0x70, 4, 0, LOG_RQ);
    pas(&mut i, 0x110, &e.rx.rq_buf);
    e.rx.rqn = create_id(h, pci, &i)?;
    e.made.rq = true;
    // The WQEs are written now, but the doorbell record must read 0 until
    // the RQ is RDY (datapath.md 6.5); then it hands them all over.
    e.rx.prepare(h.lkey);
    dma_wmb();
    let mut i = input(op::MODIFY_RQ, 0, 0x118);
    put(&mut i, 0x08, 23, 0, e.rx.rqn);
    put(&mut i, 0x20, 23, 20, 1);
    h.exec(pci, &i, &mut o)?;
    dma_wmb();
    e.rx.dbr.set_be32(DBR_RQ, u32::from(e.rx.pc));

    // Direct TIR, own frames not looped back (datapath.md 6.2, steering.md 7).
    let mut i = input(op::CREATE_TIR, 0, 0x110);
    put(&mut i, 0x3c, 23, 0, e.rx.rqn);
    put(&mut i, 0x44, 23, 0, h.td);
    e.tir = create_id(h, pci, &i)?;
    e.made.tir = true;

    // NIC RX flow table, a match-all group and its entry to the TIR
    // (steering.md 2, 3.2, 8 steps 11–14).
    let mut i = input(op::CREATE_FLOW_TABLE, 0, 0x40);
    put(&mut i, 0x10, 31, 24, FT_NIC_RX);
    put(&mut i, 0x18, 7, 0, 2);
    e.ft = create_id(h, pci, &i)?;
    e.made.ft = true;
    let mut i = input(op::CREATE_FLOW_GROUP, 0, 0x400);
    put(&mut i, 0x10, 31, 24, FT_NIC_RX);
    put(&mut i, 0x14, 23, 0, e.ft);
    e.fg = create_id(h, pci, &i)?;
    e.made.fg = true;
    let mut i = input(op::SET_FLOW_TABLE_ENTRY, 0, 0x348);
    put(&mut i, 0x10, 31, 24, FT_NIC_RX);
    put(&mut i, 0x14, 23, 0, e.ft);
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
        e.events.eq.num, e.tx.cq.num, e.rx.cq.num, e.tis, e.tx.sqn, e.rx.rqn, e.tir, e.ft, e.fg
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
pub fn close(e: Eth, h: &mut Hca, pci: &mut PciIo) {
    let m = &e.made;
    let mut ok = !h.cmdq.stuck();
    if m.fte {
        let mut i = input(op::DELETE_FLOW_TABLE_ENTRY, 0, 0x40);
        put(&mut i, 0x10, 31, 24, FT_NIC_RX);
        put(&mut i, 0x14, 23, 0, e.ft);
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
    if m.rq {
        ok &= destroy(h, pci, op::DESTROY_RQ, e.rx.rqn);
    }
    if m.sq {
        ok &= destroy(h, pci, op::DESTROY_SQ, e.tx.sqn);
    }
    if m.tis {
        ok &= destroy(h, pci, op::DESTROY_TIS, e.tis);
    }
    if m.rx_cq {
        ok &= destroy(h, pci, op::DESTROY_CQ, e.rx.cq.num);
    }
    if m.tx_cq {
        ok &= destroy(h, pci, op::DESTROY_CQ, e.tx.cq.num);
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
}
