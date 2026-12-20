//! Run the production SQ/retirement path with a memory-backed device.
//! Only the mock CQ can release frame ownership to the fake stack.
use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering::Relaxed};

#[allow(dead_code)]
#[path = "../../../src/crates/drivers/net/mlx5/src/layout.rs"]
mod layout;
use layout::{cqe, lso, wqe};
macro_rules! alarm { ($($a:tt)*) => { eprintln!($($a)*) } }
#[path = "../../../src/crates/drivers/net/mlx5/src/eth/send.rs"]
mod send;

const TX_SLOTS: usize = 8;
const MAX_FRAME: usize = 1518;
const DBR_TX_CQ: usize = 64;
const DBR_SQ: usize = 0;
const UAR_BF: [usize; 2] = [0x800, 0x900];
fn dma_wmb() {}

struct Frame { id: usize, bytes: Vec<u8>, segment: bool, group: usize }
impl Frame {
    fn bytes(&self) -> &[u8] { &self.bytes }
    fn len(&self) -> usize { self.bytes.len() }
    fn data_phys(&self) -> u64 { 0x1_0000_0000 + (self.id as u64) * 4096 }
    fn needs_tcp_checksum(&self) -> bool { true }
    fn tcp_segment(&self) -> bool { self.segment }
}
#[derive(Default)]
struct FrameQueue(VecDeque<Frame>);
impl FrameQueue {
    fn new() -> Self { Self::default() }
    fn push(&mut self, f: Frame) { self.0.push_back(f) }
    fn pop(&mut self) -> Option<Frame> { self.0.pop_front() }
    fn len(&self) -> usize { self.0.len() }
    fn is_empty(&self) -> bool { self.0.is_empty() }
}

struct TxQueue<'a> {
    pending: FrameQueue,
    done: &'a mut Vec<usize>,
    reap: bool,
}
impl TxQueue<'_> {
    fn front_count(&self) -> usize { self.pending.0.front().map_or(0, |f| f.group) }
    fn pending(&self) -> bool { !self.pending.is_empty() }
    fn dequeue(&mut self) -> Option<Frame> { self.pending.pop() }
    fn peek_segment(&self) -> Option<&[u8]> {
        self.pending.0.front().filter(|f| f.tcp_segment()).map(Frame::bytes)
    }
    fn done(&mut self, f: Frame) { self.done.push(f.id) }
    fn request_reap(&mut self) { self.reap = true }
}

#[derive(Default)]
struct Lane {
    frames: AtomicU64, requests: AtomicU64, stalls: AtomicU64,
    bulk: AtomicU64, lso: AtomicU64, segments: AtomicU64, bells: AtomicU64, completions: AtomicU64,
}
#[derive(Default)]
struct Port { sent: [Lane; 1], tx_offloaded: AtomicUsize, tso: AtomicUsize }

struct Entry(u16, u8);
impl Entry {
    fn be16(&self, pos: usize) -> u16 { assert_eq!(pos, cqe::WQE_COUNTER); self.0 }
    fn u8(&self, pos: usize) -> u8 { if pos == cqe::OP_OWN { self.1 << 4 } else { 0 } }
}
#[derive(Default)]
struct Ring { cc: u32, entries: VecDeque<Entry> }
impl Ring {
    fn next(&mut self) -> Option<Entry> {
        let e = self.entries.pop_front()?;
        self.cc += 1;
        Some(e)
    }
    fn complete(&mut self, index: u16) { self.entries.push_back(Entry(index, cqe::OP_REQ)) }
}
struct Sq([[u8; 64]; TX_SLOTS]);
impl Sq {
    fn put_block(&mut self, index: usize, bytes: &[u8; 64]) { self.0[index] = *bytes }
}
#[derive(Default)]
struct Doorbell { values: [u32; 17], writes: Vec<(usize, u64)> }
impl Doorbell {
    fn set_be32(&mut self, at: usize, value: u32) { self.values[at / 4] = value }
    fn region(&mut self) -> &mut Self { self }
    fn write64(&mut self, at: usize, value: u64) { self.writes.push((at, value)) }
}
struct Posted { first: Frame, rest: FrameQueue, blocks: u16 }
struct Tx {
    cq: Ring, sq_buf: Sq, dbr: Doorbell, uar: Doorbell,
    posted: [Option<Posted>; TX_SLOTS], pc: u16, retired: u16, lane: usize,
    bf: usize, broken: bool, sqn: u32, lkey: u32, lso_bytes: usize,
}
fn setup(done: &mut Vec<usize>, pc: u16, count: usize) -> (Tx, Port, TxQueue<'_>) {
    let tx = Tx {
        cq: Ring::default(), sq_buf: Sq([[0; 64]; TX_SLOTS]),
        dbr: Doorbell::default(), uar: Doorbell::default(),
        posted: std::array::from_fn(|_| None), pc, retired: pc, lane: 0,
        bf: 0, broken: false, sqn: 88, lkey: 123, lso_bytes: 8 * 1460,
    };
    let port = Port { tso: AtomicUsize::new(8), ..Default::default() };
    let mut pending = FrameQueue::new();
    for id in 0..count {
        let mut bytes = vec![0; lso::HEADER + 1460];
        bytes[12..15].copy_from_slice(&[8, 0, 0x45]);
        bytes[16..18].copy_from_slice(&1500u16.to_be_bytes());
        bytes[23] = 6;
        bytes[38..42].copy_from_slice(&(1460 * id as u32).to_be_bytes());
        bytes[46..48].copy_from_slice(&[0x50, 0x18]);
        pending.push(Frame { id, bytes, segment: true, group: 1 });
    }
    (tx, port, TxQueue { pending, done, reap: false })
}

#[test]
fn one_cqe_releases_eight_buffers_across_both_wraps() {
    let mut done = Vec::new();
    let (mut tx, port, mut queue) = setup(&mut done, 65535, 9);
    tx.flush(&mut queue, &port);
    assert_eq!((tx.pc, tx.retired), (5, 65535));
    assert!(queue.done.is_empty() && queue.reap && !queue.pending());
    assert_eq!(tx.sq_buf.0[7][3], 0x0e);
    assert_eq!(tx.sq_buf.0[3][3], 0x0a);
    assert_eq!(tx.dbr.values[..2], [5, 5]);
    assert_eq!(tx.uar.writes, [(0x800, u64::from_le_bytes(tx.sq_buf.0[3][..8].try_into().unwrap()))]);
    let s = &port.sent[0];
    assert_eq!((s.requests.load(Relaxed), s.lso.load(Relaxed), s.segments.load(Relaxed)), (2, 1, 8));
    port.tso.store(0, Relaxed);
    tx.cq.complete(65535);
    tx.flush(&mut queue, &port);
    assert_eq!(*queue.done, (0..8).collect::<Vec<_>>());
    assert_eq!((tx.retired, tx.dbr.values[16]), (3, 1));
    queue.reap = false;
    tx.cq.complete(3);
    tx.flush(&mut queue, &port);
    assert!(!queue.reap && tx.posted.iter().all(Option::is_none));
    assert_eq!(*queue.done, (0..9).collect::<Vec<_>>());
    assert_eq!((s.frames.load(Relaxed), s.completions.load(Relaxed)), (9, 9));
    assert_eq!(port.tx_offloaded.load(Relaxed), 9);
}

#[test]
fn no_space_keeps_tail_queued_until_completion() {
    let mut done = Vec::new();
    let (mut tx, port, mut q) = setup(&mut done, 0, 13);
    // Three single sends leave just two blocks, enough for a pair.
    for f in q.pending.0.iter_mut().take(3) { f.segment = false; }
    tx.flush(&mut q, &port);
    assert_eq!((tx.pc, q.pending.len()), (8, 8));
    assert_eq!(tx.sq_buf.0[6][3], 0x0e);
    let s = &port.sent[0];
    assert_eq!((s.stalls.load(Relaxed), s.segments.load(Relaxed)), (1, 2));
    tx.cq.complete(0);
    tx.cq.complete(2);
    tx.flush(&mut q, &port);
    assert_eq!((tx.retired, tx.pc, q.pending()), (4, 12, false));
    assert_eq!(tx.uar.writes[1].0, 0x900);
    assert_eq!(*q.done, [0, 1]);
    for i in [4, 6, 8] { tx.cq.complete(i); }
    tx.flush(&mut q, &port);
    assert_eq!(*q.done, (0..13).collect::<Vec<_>>());
    assert_eq!((s.requests.load(Relaxed), s.lso.load(Relaxed), s.segments.load(Relaxed)), (5, 2, 10));
}

#[test]
fn retransmit_marker_breaks_run_even_when_wire_bytes_match() {
    let mut done = Vec::new();
    let (mut tx, port, mut q) = setup(&mut done, 0, 6);
    q.pending.0[2].segment = false;
    tx.flush(&mut q, &port);
    assert_eq!([0, 2, 4].map(|i| tx.sq_buf.0[i][3]), [0x0e, 0x0a, 0x0e]);
    assert_eq!(tx.pc, 7);
    for i in [0, 2, 4] { tx.cq.complete(i); }
    tx.flush(&mut q, &port);
    assert_eq!(*q.done, [0, 1, 2, 3, 4, 5]);
}

#[test]
fn bad_completion_cannot_free_the_wrong_buffers() {
    for entry in [Entry(2, cqe::OP_REQ), Entry(0, 0xd)] {
        let mut done = Vec::new();
        let (mut tx, port, mut q) = setup(&mut done, 0, 18);
        tx.flush(&mut q, &port);
        tx.cq.entries.push_back(entry);
        tx.flush(&mut q, &port);
        assert!(tx.broken && q.done.is_empty() && q.pending.len() == 2);
        assert_eq!((tx.pc, tx.retired), (8, 0));
        assert!(tx.posted[0].is_some() && tx.posted[4].is_some());
    }
}

#[test]
fn tcp_group_waits_for_space_and_uses_payload_addresses_after_disable() {
    let mut done = Vec::new();
    let (mut tx, port, mut q) = setup(&mut done, 0, 11);
    port.tso.store(0, Relaxed);
    q.pending.0[3].group = 8;
    q.pending.0[3].segment = false;
    for frame in q.pending.0.iter_mut().skip(4) {
        frame.bytes.truncate(if frame.id == 10 { 501 } else { 1460 });
        frame.segment = false;
    }
    tx.flush(&mut q, &port);
    assert_eq!((tx.pc, q.pending.len(), q.front_count()), (6, 8, 8));
    tx.cq.complete(0);
    tx.flush(&mut q, &port);
    assert_eq!((tx.pc, q.pending.len()), (10, 0));
    let blocks: Vec<_> = (6..10).flat_map(|i| tx.sq_buf.0[i % TX_SLOTS]).collect();
    assert_eq!(blocks[3], 0x0e);
    for n in 0..8 {
        let start = (6 + n) * 16;
        let addr = u64::from_be_bytes(blocks[start+8..start+16].try_into().unwrap());
        let offset = if n == 0 { 54 } else { 0 };
        assert_eq!(addr, 0x1_0000_0000 + (3 + n as u64) * 4096 + offset);
        assert_eq!(layout::get(&blocks, start, 31, 0), if n == 7 { 501 } else { 1460 });
    }
    for i in [2, 4, 6] { tx.cq.complete(i); }
    tx.flush(&mut q, &port);
    assert_eq!(port.sent[0].bulk.load(Relaxed), 1);
    assert_eq!(*q.done, (0..11).collect::<Vec<_>>());
}
