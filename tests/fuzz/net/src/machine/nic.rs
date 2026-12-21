//! The machine's NIC: a `net::NetDriver` whose hardware is the fuzzer. What
//! the stack transmits is taken off its queue as a driver's ring takes it,
//! copied onto the wire for the world to see, and handed back to the stack
//! as a finished frame; what the world puts on the wire for the machine
//! comes up at the next receive pass, in frames from the pool, as a
//! driver's harvest does. And its ring can fill: the stack's queue then
//! backs up, as it does behind a NIC that has stopped taking frames, until
//! the world lets it drain.

use std::collections::VecDeque;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
pub static RX_VERIFIED: AtomicBool = AtomicBool::new(false);
pub static TCP_OFFLOAD: AtomicBool = AtomicBool::new(false);
pub static COMPLETED: AtomicUsize = AtomicUsize::new(0);
pub static TCP_BULK: AtomicUsize = AtomicUsize::new(0);
pub static GROUPS: AtomicUsize = AtomicUsize::new(0);
pub static ADJACENT: AtomicUsize = AtomicUsize::new(0);

// Exercise the driver's actual header and sequence checks against frames
// built by the TCP stack. Keep the model wire at individual packet granularity.
#[allow(dead_code)]
#[path = "../../../../../src/crates/drivers/net/mlx5/src/layout.rs"]
mod mlx5;

use super::sched;

/// The NICs there are: eth0, which every target has, and a second a target
/// may register for itself -- a device none of the machine's services
/// listens on, as the hypervisor's switch is (`targets::tcp`).
pub const NICS: usize = 2;

pub struct FuzzNic {
    index: usize,
}

pub static DRIVERS: [FuzzNic; NICS] = [FuzzNic { index: 0 }, FuzzNic { index: 1 }];

pub struct Wire {
    /// What the stack sent out of each NIC, oldest first.
    pub out: [VecDeque<Vec<u8>>; NICS],
    /// What has arrived at each, for its next receive pass.
    pub inbound: [VecDeque<Vec<u8>>; NICS],
    /// Each NIC's transmit ring is full: nothing more is taken off the
    /// stack's queue.
    pub stalled: [bool; NICS],
    /// Frames a receive pass could not have from the pool, nor the
    /// allocator: dropped, as a NIC with no buffer posted drops them.
    pub no_buffer: u64,
    /// When each NIC's transmit side last started again: what it takes
    /// then is what queued up while it was stopped, made any time before.
    pub unstalled_at: [u64; NICS],
}

pub static WIRE: Mutex<Wire> = Mutex::new(Wire {
    out: [const { VecDeque::new() }; NICS],
    inbound: [const { VecDeque::new() }; NICS],
    stalled: [false; NICS],
    no_buffer: 0,
    unstalled_at: [0; NICS],
});

pub fn wire() -> std::sync::MutexGuard<'static, Wire> {
    WIRE.lock().unwrap_or_else(|e| e.into_inner())
}

/// The NIC's transmit side stops taking frames -- a ring full, a link
/// down -- or starts again: and then, as its completion interrupt would, it
/// has the stack hand it what queued up meanwhile.
pub fn stall(index: usize, stalled: bool) {
    {
        let mut w = wire();
        if w.stalled[index] && !stalled {
            w.unstalled_at[index] = sched::now();
        }
        w.stalled[index] = stalled;
    }
    if !stalled {
        sched::softirq_raise(kcore::softirq::TYPE_NET_TX);
    }
}

impl net::NetDriver for FuzzNic {
    fn recycles_rx(&self) -> bool { true }

    // Exercise the same per-node bulk storage as hardware with a known
    // receive queue locality. All frames in the model are on node zero.
    fn receive_node(&self) -> Option<usize> { Some(0) }

    fn tcp_tx_checksum(&'static self) -> Option<&'static AtomicBool> {
        (self.index == 0).then_some(&TCP_OFFLOAD)
    }

    fn tcp_bulk(&'static self) -> Option<&'static AtomicUsize> {
        (self.index == 0).then_some(&TCP_BULK)
    }

    type Tx = ();
    type Rx = ();

    /// Under the device's transmit lock, interrupts off: nothing of the
    /// kernel's is allocated here, and what the wire keeps is the fuzzer's.
    fn flush_tx(&'static self, _tx: &mut (), queue: &mut net::TxQueue<'_>) {
        sched::harness(|| {
            let mut w = wire();
            if w.stalled[self.index] {
                return;
            }
            while let Some(frame) = queue.dequeue() {
                if frame.tcp_segment() {
                    assert!(frame.needs_tcp_checksum());
                    if let Some(run) = mlx5::lso::Run::new(frame.bytes(), 8, 8 * 1460, 4) {
                        if queue.peek_segment().is_some_and(|b| run.accepts(b)) {
                            ADJACENT.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                }
                let mut bytes = frame.bytes().to_vec();
                if frame.needs_tcp_checksum() {
                    let ip = &bytes[14..];
                    assert_eq!(ip[0], 0x45);
                    assert_eq!(ip[9], netwire::IP_PROTO_TCP);
                    assert_eq!(&bytes[50..52], &[0, 0]);
                    let sum = netwire::tcp::checksum(netwire::ip::src(ip), netwire::ip::dst(ip), &ip[20..]);
                    bytes[50..52].copy_from_slice(&sum.to_be_bytes());
                    COMPLETED.fetch_add(1, Ordering::Relaxed);
                }
                w.out[self.index].push_back(bytes);
                // Emulate hardware division at MSS independently of the
                // driver's WQE encoder, including an odd-sized short tail.
                let count = frame.tcp_group();
                if count > 1 {
                    assert!(mlx5::lso::Run::new(frame.bytes(), count, 8 * 1460, 4).is_some());
                    GROUPS.fetch_add(1, Ordering::Relaxed);
                    let seq = netwire::be32(frame.bytes(), 38);
                    let mss = frame.len() - 54;
                    for index in 1..count {
                        let part = queue.dequeue().expect("group split on admission");
                        assert!(part.len() <= mss && (part.len() == mss || index + 1 == count));
                        let mut b = frame.bytes()[..54].to_vec();
                        b.extend_from_slice(part.bytes());
                        netwire::set_be32(&mut b, 38, seq.wrapping_add((index * mss) as u32));
                        netwire::set_be16(&mut b, 16, (40 + part.len()) as u16);
                        netwire::set_be16(&mut b, 24, 0);
                        let sum = netwire::checksum(&b[14..34]);
                        netwire::set_be16(&mut b, 24, sum);
                        let ip = &b[14..];
                        let sum = netwire::tcp::checksum(netwire::ip::src(ip), netwire::ip::dst(ip), &ip[20..]);
                        netwire::set_be16(&mut b, 50, sum);
                        w.out[self.index].push_back(b);
                        COMPLETED.fetch_add(1, Ordering::Relaxed);
                        queue.done(part);
                    }
                }
                /* Sent: the frame back to the stack, to release off the
                 * lock -- never dropped here. */
                queue.done(frame);
            }
        });
        sched::harness(sched::world_kick);
    }

    /// From the receive soft IRQ: what arrived, into frames, up the stack.
    fn process_rx(&'static self, _rx: &mut (), queue: &mut net::RxQueue<'_>) {
        let arrived: Vec<Vec<u8>> = sched::harness(|| wire().inbound[self.index].drain(..).collect());
        let mut frames = net::FrameQueue::new();
        let mut spares = [const { None }; 64];
        let count = queue.recycled(&mut spares[..arrived.len().min(64)]);
        let mut reuse = spares[..count].iter_mut().filter_map(Option::take);
        for bytes in arrived {
            let frame = reuse.next().inspect(|f| {
                assert_eq!(f.len(), 0);
                assert_eq!(f.room(), f.capacity());
                assert!(!f.needs_tcp_checksum());
            }).or_else(|| net::Frame::alloc_rx(bytes.len())).and_then(|mut f| f.fill(&bytes).then_some(f));
            match frame {
                Some(mut f) => {
                    if RX_VERIFIED.load(Ordering::Relaxed) {
                        f.mark_tcp_verified();
                    } else if queue.time_acks() && bytes.len() <= 134 {
                        let now = sched::now();
                        f.mark_rx_time(now.saturating_sub(40_000), now.saturating_sub(64_000));
                    }
                    frames.push(f);
                }
                None => sched::harness(|| wire().no_buffer += 1),
            }
        }
        queue.deliver(&mut frames);
    }
}
