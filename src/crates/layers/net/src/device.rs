//! The network devices: the queues between a driver and the stack, the UDP
//! listeners, the receive dispatch, and the table of them all.
//!
//! A driver registers as a `NetDriver` and is then only asked two things:
//! empty the transmit queue into the hardware, and harvest the hardware into
//! the receive queue. Everything between -- the queueing, the batching, the
//! protocol dispatch and the counters -- is here.
//!
//! Drivers and this crate's own services call in directly. What is left of a
//! C ABI, at the bottom, is what a loadable module binds by name
//! (`kcore::net`): a module is linked on its own.
//!
//! Three things are the way they are because a profile said so, and they are
//! worth not undoing:
//!
//! - The receive queue is **spliced whole** and dispatched with the lock
//!   down. Taking and releasing it per frame, with interrupts off, was the
//!   top of the receive path at thirty-seven thousand packets a second.
//! - The listener table is **copied once per batch**, not looked up per
//!   datagram, and a callback runs with the lock down. Under the lock it
//!   held the NIC's own interrupt back for the length of every callback.
//! - The per-protocol counters are **per CPU and plain**. Shared atomics on
//!   the datapath are what all of this exists to remove.

use alloc::boxed::Box;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};

use kcore::once::Once;
use kcore::percpu::{ConstInit, LocalCounter, PerCpu};
use kcore::sync::{IrqSpinLock, PreemptSpinLock};
use kcore::klog;

use crate::frame::{Frame, FrameQueue};
use crate::wire::{eth, ip, udp, Mac, ETH_HDR_LEN, ETH_TYPE_ARP, ETH_TYPE_IP,
                  IP_HDR_LEN, IP_PROTO_ICMP, IP_PROTO_TCP, IP_PROTO_UDP, UDP_HDR_LEN};

pub const MAX_DEVICES: usize = kcore::net::MAX_DEVICES;
const NAME_MAX: usize = 32;
/// The longest name `DeviceTable::free_eth_name` hands out: `eth` and the
/// two digits a table of MAX_DEVICES needs.
pub const ETH_NAME_MAX: usize = 5;
const _: () = assert!(MAX_DEVICES <= 100 && ETH_NAME_MAX < NAME_MAX);

const TX_CAPACITY: usize = 256;
const RX_CAPACITY: usize = 256;
pub const RX_LANES: usize = kcore::net::RX_LANES;
pub const RX_TYPES: [usize; RX_LANES] = [
    kcore::softirq::TYPE_NET_RX,
    kcore::softirq::TYPE_NET_RX_1,
    kcore::softirq::TYPE_NET_RX_2,
    kcore::softirq::TYPE_NET_RX_3,
];
pub const RX_MASK: usize = (1 << kcore::softirq::TYPE_NET_RX)
    | (1 << kcore::softirq::TYPE_NET_RX_1)
    | (1 << kcore::softirq::TYPE_NET_RX_2)
    | (1 << kcore::softirq::TYPE_NET_RX_3);
pub const TX_LANES: usize = RX_LANES;
pub const TX_TYPES: [usize; TX_LANES] = [
    kcore::softirq::TYPE_NET_TX,
    kcore::softirq::TYPE_NET_TX_1,
    kcore::softirq::TYPE_NET_TX_2,
    kcore::softirq::TYPE_NET_TX_3,
];
pub const TX_MASK: usize = (1 << kcore::softirq::TYPE_NET_TX)
    | (1 << kcore::softirq::TYPE_NET_TX_1)
    | (1 << kcore::softirq::TYPE_NET_TX_2)
    | (1 << kcore::softirq::TYPE_NET_TX_3);

/// DHCP, DNS and the shell take three at boot; every block server takes one
/// more.
pub const MAX_LISTENERS: usize = 16;

/// Why a UDP listener was refused
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ListenError {
    /// Someone has the port already -- the UDP shell, DHCP, another server.
    PortTaken,
    /// The device's listener table is full.
    TableFull,
    /// Port 0.
    Invalid,
}

/// How long a wait for a callback to return goes before it is said, and
/// again: a join's ten seconds (`Task::wait`).
const WAIT_REPORT_NS: u64 = 10 * kcore::consts::NS_PER_SEC;

/// What `kernel_net_udp_listen` answers a module (kcore::net::ListenError).
use ffi::net::{NET_LISTEN_INVALID as LISTEN_INVALID, NET_LISTEN_OK as LISTEN_OK,
               NET_LISTEN_PORT_TAKEN as LISTEN_PORT_TAKEN, NET_LISTEN_TABLE_FULL as LISTEN_TABLE_FULL};

/// How many frames cross from a driver, or to one, in a single call.
const HANDLE_CHUNK: usize = 64;

/* ---- what a driver gives the stack ---- */

/// A NIC's driver. There are two things the stack asks of it, and each comes
/// with the state only that call touches, lent for the length of the call:
///
/// - `flush_tx`, with the device's transmit lock held around it, so one at a
///   time per device: it is handed the transmit side as `&mut Self::Tx`;
/// - `process_rx`, from the receive soft IRQ of its lane, which the kernel
///   runs on one CPU at a time per lane: it is handed the receive side as
///   `&mut Self::Rx`. Different lanes may run in parallel.
///
/// Everything else of the driver -- what an interrupt handler or a shell
/// command looks at -- is `&self`, shared between whatever runs: registers,
/// atomics, locks. So a driver has no `UnsafeCell` with a comment saying who
/// may touch it; who may touch it is who is handed it. The transmit side
/// lives *inside* the transmit lock and the receive side behind the receive
/// path's `RxContext`, so none of that is a promise: it is how the borrow
/// checker sees it.
pub trait NetDriver: Sync + 'static {
    /// Node of the driver's receive DMA, if known at registration.
    fn receive_node(&self) -> Option<usize> { None }

    /// The RX path can repost full-size pooled frames from this device.
    fn recycles_rx(&self) -> bool { false }

    /// A driver that reserves extra SQs may leave them idle for comparison.
    /// The caller switches only between traffic runs, with no pending sends.
    fn tx_spread(&'static self) -> Option<&'static AtomicBool> { None }

    /// A driver that can complete IPv4 TCP frames marked on enqueue.
    fn tcp_tx_checksum(&'static self) -> Option<&'static AtomicBool> { None }

    /// Maximum number of plain TCP segments per hardware request.
    /// Once published, a group must be sent intact even after disabling
    /// the setting. Drivers without this hook receive only full frames.
    /// Group buffers are read-only, including payload continuations.
    /// TCP may still own the bytes after the SQ completes.
    fn tcp_bulk(&'static self) -> Option<&'static AtomicUsize> { None }

    /// What only `flush_tx` touches: the transmit ring and what is on it.
    type Tx: Send + 'static;
    /// What only `process_rx` touches: the receive ring and what is posted.
    type Rx: Send + 'static;

    /// Give back what the hardware has finished sending and send what the
    /// stack has queued. Called under the device's transmit lock, interrupts
    /// off: no sleeping, no allocating -- and no *freeing*: a frame finished
    /// with goes to `queue.done`, never out of scope.
    fn flush_tx(&'static self, tx: &mut Self::Tx, queue: &mut TxQueue<'_>);

    /// Take what the hardware has received and hand it up.
    fn process_rx(&'static self, rx: &mut Self::Rx, queue: &mut RxQueue<'_>);
}

/// A driver's transmit side with its type erased: what the device keeps
/// under its transmit lock.
trait TxHalf: Send {
    fn flush(&mut self, queue: &mut TxQueue<'_>);
}

/// A driver's receive side, the same.
trait RxHalf: Send {
    fn process(&mut self, queue: &mut RxQueue<'_>);
}

struct TxOf<D: NetDriver> {
    driver: &'static D,
    state: D::Tx,
}

impl<D: NetDriver> TxHalf for TxOf<D> {
    fn flush(&mut self, queue: &mut TxQueue<'_>) {
        self.driver.flush_tx(&mut self.state, queue);
    }
}

struct RxOf<D: NetDriver> {
    driver: &'static D,
    state: Option<D::Rx>,
}

impl<D: NetDriver> RxHalf for RxOf<D> {
    fn process(&mut self, queue: &mut RxQueue<'_>) {
        if let Some(state) = &mut self.state {
            self.driver.process_rx(state, queue);
        }
    }
}

/// The stack's transmit queue, for the length of one `flush_tx`: a borrow of
/// what the held transmit lock guards, which is why it cannot outlive the
/// call or be reached from anywhere else.
pub struct TxQueue<'a> {
    queue: &'a mut FrameQueue,
    done: &'a mut FrameQueue,
    reap: bool,
    /// What `dequeue` handed the driver, counted here and added to the
    /// device's counters once, when the flush is done: an atomic add per
    /// frame -- two, with the bytes -- is what the transmit path needs least.
    frames: usize,
    bytes: usize,
}

impl TxQueue<'_> {
    /// Any frames left on this lane for another driver pass.
    pub fn pending(&self) -> bool { !self.queue.is_empty() }

    /// Inspect a new, checksum-offloaded TCP segment without taking it.
    /// The lane lock keeps this the head until the next dequeue.
    pub fn peek_segment(&self) -> Option<&[u8]> {
        self.queue.peek_segment()
    }

    /// Reserve descriptor space for the whole group before dequeue.
    pub fn front_count(&self) -> usize { self.queue.front_count() }

    /// The next frame to send, or None when the queue is empty.
    ///
    /// The frame's buffer is what the hardware is about to read: keep it --
    /// in the ring's shadow of what is posted -- until the hardware says it
    /// is done, and then hand it to `done`. Dropped earlier, the buffer goes
    /// back to the pool and out again while the card is still reading it.
    pub fn dequeue(&mut self) -> Option<Frame> {
        let frame = self.queue.pop()?;
        self.frames += 1;
        // The NIC repeats the first header on each continuation.
        self.bytes += frame.len() + (frame.tcp_group() - 1) * (ETH_HDR_LEN + IP_HDR_LEN + crate::wire::tcp::HDR_LEN);
        Some(frame)
    }

    /// A transmitted frame, for release once the lock is down. Never dropped
    /// here instead: dropping frees, a free can reach the page allocator,
    /// which shoots down the TLB on every other CPU and waits for each -- and
    /// a CPU spinning on this lock has interrupts off and never answers.
    pub fn done(&mut self, frame: Frame) {
        self.done.push(frame);
    }

    /// Ask for the next transmit softirq to call the driver even if no
    /// new frames are waiting. A polling driver with DMA still in flight
    /// renews this request until it has reaped its last completion.
    pub fn request_reap(&mut self) {
        self.reap = true;
    }
}

/// The stack's receive queue, for the length of one `process_rx`.
pub struct RxQueue<'a> {
    dev: &'a Device,
    lane: usize,
}

impl RxQueue<'_> {
    /// Whether this interface requested timestamps on short RX frames.
    pub fn time_acks(&self) -> bool {
        self.dev.ack.timing.enabled()
    }

    /// Fill a prefix of empty slots with reset pool frames from the
    /// same receive lane. Use ordinary allocation for any remainder.
    pub fn recycled(&self, dest: &mut [Option<Frame>]) -> usize {
        self.dev.gro.recycle.take(self.lane, dest)
    }

    /// An upper bound for gathering another burst before dispatch. A
    /// concurrent producer can still take space before delivery.
    pub fn room(&self) -> usize {
        RX_CAPACITY.saturating_sub(self.dev.rx_pending_lane(self.lane))
    }

    /// One received frame, to the stack. What the queue has no room for is
    /// released.
    pub fn enqueue(&mut self, frame: Frame) {
        let mut frames = FrameQueue::new();
        frames.push(frame);
        self.deliver(&mut frames);
    }

    /// A whole harvest at once: the receive queue's lock is taken once for
    /// the batch rather than once per frame, which at tens of thousands of
    /// packets a second is the difference between a lock acquisition being
    /// noise and being the top of the receive path in a profile. `frames` is
    /// empty after: what found no room is released here, with the lock down.
    pub fn deliver(&mut self, frames: &mut FrameQueue) {
        if frames.is_empty() {
            return;
        }
        self.dev.enqueue_rx_lane(self.lane, frames);
        let left = frames.len();
        if left != 0 {
            self.dev.rx_full.fetch_add(left, Ordering::Relaxed);
        }
        drop(frames.take());
    }
}

/* ---- the receive path, as a value ---- */

/// Being inside a receive lane's dispatch, as a value. The lane's soft IRQ
/// type is serial, while different lanes may run on different CPUs at once.
pub struct RxContext {
    lane: usize,
}

/// What one receive lane touches: a driver's receive ring, the replies a
/// listener gathers during a batch. Each lane has a value of its own, so two
/// lanes never alias one through a shared `UnsafeCell`.
pub struct RxOwned<T>([core::cell::UnsafeCell<T>; RX_LANES]);

/* Different cells may run on different CPUs at once, never the same cell. */
unsafe impl<T: Send> Sync for RxOwned<T> {}

impl<T> RxOwned<T> {
    pub fn from_fn(mut make: impl FnMut() -> T) -> Self {
        Self(core::array::from_fn(|_| core::cell::UnsafeCell::new(make())))
    }

    #[inline]
    pub fn get<'a>(&'a self, rx: &'a mut RxContext) -> &'a mut T {
        unsafe { &mut *self.0[rx.lane].get() }
    }
}

/// What a device is from the moment it is registered, and never changes.
struct Identity {
    name: [u8; NAME_MAX],
    name_len: usize,
    mac: Mac,
}

/* ---- listeners ---- */

/// What `Nic::listen` hands datagrams to: a service of this crate.
pub trait UdpHandler: Sync + 'static {
    /// One datagram's frame, lent for the length of the call.
    fn on_frame(&'static self, frame: Lent<'_>, rx: &mut RxContext);
}

/// A frame the receive path lends a listener for the length of one call.
pub struct Lent<'a>(&'a Frame);

impl Lent<'_> {
    /// The frame's bytes, Ethernet header first.
    ///
    /// Lent, and kept by nobody in the image past the call: a frame has one
    /// owner here, so `data_mut` is one writer's. (A `retain` that made a
    /// second owner of the same buffer, from `&self`, let safe code hold two
    /// `&mut` slices of it; nothing called it. A module keeps a frame it was
    /// lent through kcore's `Lent::retain`, across the C ABI, where no
    /// reference of the image's is live.)
    pub fn bytes(&self) -> &[u8] {
        self.0.bytes()
    }
}

/// Who a datagram goes to.
#[derive(Clone, Copy)]
enum Sink {
    /// A service of this crate.
    Handler { handler: &'static dyn UdpHandler },
    /// A module's, across the C ABI: the frame as a word, lent for the call.
    /// `batch_end`: it is also told when a receive batch ends, for a
    /// listener that answers from the receive path and hands its replies
    /// over together -- the load target, which is a module.
    Callback {
        frame_cb: extern "C" fn(ctx: *mut u8, frame: usize, lane: usize),
        batch_end: Option<extern "C" fn(ctx: *mut u8, lane: usize)>,
        ctx: usize,
    },
}

/// What the receive path hands a datagram to.
#[derive(Clone, Copy)]
struct Listener {
    port: u16,
    /// What takes this listener away and nobody else's on the port: the
    /// handler's address, or a callback's context
    key: usize,
    sink: Option<Sink>,
}

const NO_LISTENER: Listener = Listener { port: 0, key: 0, sink: None };

struct Listeners {
    table: [Listener; MAX_LISTENERS],
    count: usize,
}

/* ---- counters ----
 *
 * Per CPU, and added to with no bus lock. This is a datapath, and a counter
 * every arriving packet increments on one cache line is the thing this layer
 * has spent its history removing. The CPU is read once per batch, not once
 * per frame. */

#[repr(align(64))]
struct RxCounters {
    icmp: LocalCounter,
    udp: LocalCounter,
    tcp: LocalCounter,
    arp: LocalCounter,
    other: LocalCounter,
    drop: LocalCounter,
    /// What NAT took, to forward or to drop, before the protocols saw it
    nat: LocalCounter,
}

#[repr(align(64))]
struct TxCounters {
    icmp: LocalCounter,
    udp: LocalCounter,
    tcp: LocalCounter,
    arp: LocalCounter,
    other: LocalCounter,
}

#[repr(align(64))]
struct RxLaneCounters {
    frames: [LocalCounter; RX_LANES],
    bytes: [LocalCounter; RX_LANES],
}

impl ConstInit for RxCounters {
    const INIT: Self = RxCounters {
        icmp: LocalCounter::new(), udp: LocalCounter::new(), tcp: LocalCounter::new(),
        arp: LocalCounter::new(), other: LocalCounter::new(), drop: LocalCounter::new(),
        nat: LocalCounter::new(),
    };
}

impl ConstInit for TxCounters {
    const INIT: Self = TxCounters {
        icmp: LocalCounter::new(), udp: LocalCounter::new(), tcp: LocalCounter::new(),
        arp: LocalCounter::new(), other: LocalCounter::new(),
    };
}

impl ConstInit for RxLaneCounters {
    const INIT: Self = RxLaneCounters {
        frames: [const { LocalCounter::new() }; RX_LANES],
        bytes: [const { LocalCounter::new() }; RX_LANES],
    };
}

/* ---- a device ---- */

/// What the transmit lock guards.
struct Tx {
    queue: FrameQueue,
    reap: bool,
    /// Transmitted frames waiting to be released off the lock
    done: FrameQueue,
    /// The driver's transmit side, from registration on. In here because
    /// this lock is what makes `flush_tx` one at a time: whoever holds it
    /// has the queue and the driver's ring together, and nobody else either.
    driver: Option<Box<dyn TxHalf>>,
}

impl Tx {
    /// The driver's turn: what is queued, into the hardware -- and what it
    /// took, onto the device's counters.
    fn flush(&mut self, sent: &Counted) {
        let Tx { queue, done, driver, reap } = self;
        if let Some(driver) = driver.as_mut() {
            let mut q = TxQueue { queue, done, reap: false, frames: 0, bytes: 0 };
            driver.flush(&mut q);
            *reap = q.reap;
            sent.add(q.frames, q.bytes);
        }
    }
}

/// Frames and their bytes, counted for good: what `net` and the management
/// bus report. Each pass adds what it moved once, at its end.
struct Counted {
    frames: AtomicUsize,
    bytes: AtomicUsize,
}

impl Counted {
    const fn new() -> Counted {
        Counted { frames: AtomicUsize::new(0), bytes: AtomicUsize::new(0) }
    }

    fn add(&self, frames: usize, bytes: usize) {
        if frames != 0 {
            self.frames.fetch_add(frames, Ordering::Relaxed);
            self.bytes.fetch_add(bytes, Ordering::Relaxed);
        }
    }

    fn frames(&self) -> usize {
        self.frames.load(Ordering::Relaxed)
    }

    fn bytes(&self) -> usize {
        self.bytes.load(Ordering::Relaxed)
    }
}

/// One writer under the lane lock except for waits by application
/// senders. Readers sample the length as a hint without taking a lock.
#[repr(align(64))]
struct TxLoad {
    depth: AtomicUsize,
    peak: AtomicUsize,
    retries: AtomicUsize,
    recovered: AtomicUsize,
    dropped: AtomicUsize,
    waits: AtomicUsize,
    exhausted: AtomicUsize,
}

impl TxLoad {
    const fn new() -> Self {
        Self {
            depth: AtomicUsize::new(0), peak: AtomicUsize::new(0),
            retries: AtomicUsize::new(0), recovered: AtomicUsize::new(0),
            dropped: AtomicUsize::new(0), waits: AtomicUsize::new(0),
            exhausted: AtomicUsize::new(0),
        }
    }

    fn observe(&self, n: usize) {
        if self.depth.load(Ordering::Relaxed) != n {
            self.depth.store(n, Ordering::Relaxed);
            if n > self.peak.load(Ordering::Relaxed) {
                self.peak.store(n, Ordering::Relaxed);
            }
        }
    }
}

pub struct Device {
    used: AtomicBool,
    identity: Once<Identity>,
    rx_node: Once<usize>,
    node_poll: AtomicBool,
    tcp_tx_checksum: Once<&'static AtomicBool>,
    tcp_bulk: Once<&'static AtomicUsize>,

    ip: AtomicU32,
    mask: AtomicU32,
    gw: AtomicU32,

    /// Taken from a driver's interrupt handler, so interrupts go off with it:
    /// one software queue and hardware ring per transmit lane.
    tx: [IrqSpinLock<Tx>; TX_LANES],
    tx_lane_count: AtomicUsize,
    tx_load: [TxLoad; TX_LANES],
    tx_wait: AtomicBool,
    tx_balance: AtomicBool,
    tx_unlock: AtomicUsize,
    tx_limit: AtomicUsize,
    tx_moved: AtomicU64,
    tx_early: AtomicU64,
    tx_fallback: AtomicU64,
    tx_next: AtomicUsize,
    pub(crate) sizing: crate::tcp::local::Sizing,
    pub(crate) save: crate::tcp::save::Control,
    pub(crate) ack: crate::tcp::ack::Control,
    pub(crate) gro: crate::tcp::gro::Gro,
    tx_spread: Once<&'static AtomicBool>,

    rx: [IrqSpinLock<FrameQueue>; RX_LANES],
    /// Each lane's queue length, left where the poll can see it without the
    /// lock: a hint, not an invariant.
    rx_waiting: [AtomicUsize; RX_LANES],
    /// The driver's receive sides, one for each receive lane.
    rx_driver: Once<RxOwned<Box<dyn RxHalf>>>,

    /// Never taken from a hard interrupt
    listeners: PreemptSpinLock<Listeners>,
    /// Callbacks running right now. An unlisten waits for this to drain, so
    /// that what the callback reaches may be freed after it returns.
    listener_in_flight: AtomicUsize,

    rx_proto: PerCpu<RxCounters>,
    tx_proto: PerCpu<TxCounters>,
    /// What the driver took to send, and what the stack was handed
    tx_sent: Counted,
    rx_seen: Counted,
    rx_lane_seen: PerCpu<RxLaneCounters>,
    /// Datagrams refused for an address no packet may go to.
    tx_refused: AtomicUsize,
    /// Frames a driver handed up that the receive queue had no room for:
    /// dropped, as a NIC whose ring is full drops them -- and counted, where
    /// they once went without a word, a burst's tail no protocol ever saw
    rx_full: AtomicUsize,
    /// Frames the stack handed down that the transmit queue had no room
    /// for -- the driver's ring full and the queue behind it too: dropped,
    /// and counted, where a sender that filled its own queue once lost its
    /// own segments without a word
    tx_full: AtomicUsize,
}

impl Device {
    const fn new() -> Device {
        Device {
            used: AtomicBool::new(false),
            identity: Once::new(),
            rx_node: Once::new(),
            node_poll: AtomicBool::new(false),
            tcp_tx_checksum: Once::new(),
            tcp_bulk: Once::new(),
            ip: AtomicU32::new(0),
            mask: AtomicU32::new(0),
            gw: AtomicU32::new(0),
            tx: [const {
                IrqSpinLock::new(Tx {
                    queue: FrameQueue::new(), done: FrameQueue::new(), driver: None, reap: false,
                })
            }; TX_LANES],
            tx_lane_count: AtomicUsize::new(0),
            tx_load: [const { TxLoad::new() }; TX_LANES],
            tx_wait: AtomicBool::new(false),
            tx_balance: AtomicBool::new(false),
            tx_unlock: AtomicUsize::new(0),
            tx_limit: AtomicUsize::new(32),
            tx_moved: AtomicU64::new(0),
            tx_early: AtomicU64::new(0),
            tx_fallback: AtomicU64::new(0),
            tx_next: AtomicUsize::new(0),
            sizing: crate::tcp::local::Sizing::new(),
            save: crate::tcp::save::Control::new(),
            ack: crate::tcp::ack::Control::new(),
            gro: crate::tcp::gro::Gro::new(),
            tx_spread: Once::new(),
            rx: [const { IrqSpinLock::new(FrameQueue::new()) }; RX_LANES],
            rx_waiting: [const { AtomicUsize::new(0) }; RX_LANES],
            rx_driver: Once::new(),
            listeners: PreemptSpinLock::new(Listeners {
                table: [NO_LISTENER; MAX_LISTENERS],
                count: 0,
            }),
            listener_in_flight: AtomicUsize::new(0),
            rx_proto: PerCpu::new(),
            tx_proto: PerCpu::new(),
            tx_sent: Counted::new(),
            rx_seen: Counted::new(),
            rx_lane_seen: PerCpu::new(),
            tx_refused: AtomicUsize::new(0),
            rx_full: AtomicUsize::new(0),
            tx_full: AtomicUsize::new(0),
        }
    }

    pub fn name(&self) -> &[u8] {
        self.identity.get().map_or(&[], |identity| &identity.name[..identity.name_len])
    }

    pub fn mac(&self) -> Mac {
        self.identity.get().map_or([0; 6], |identity| identity.mac)
    }

    pub(crate) fn eth_index(&self) -> Option<usize> {
        let name = self.name();
        if !(4..=5).contains(&name.len()) || &name[..3] != b"eth" || !name[3..].iter().all(u8::is_ascii_digit) {
            return None;
        }
        let index = name[3..].iter().fold(0usize, |n, b| n * 10 + usize::from(b - b'0'));
        (index < MAX_DEVICES).then_some(index)
    }

    pub fn ip(&self) -> u32 {
        self.ip.load(Ordering::Acquire)
    }

    pub fn set_ip(&self, ip: u32) {
        self.ip.store(ip, Ordering::Release);
    }

    pub fn mask(&self) -> u32 {
        self.mask.load(Ordering::Acquire)
    }

    pub fn gw(&self) -> u32 {
        self.gw.load(Ordering::Acquire)
    }

    pub fn set_mask(&self, mask: u32) {
        self.mask.store(mask, Ordering::Release);
    }

    pub fn set_gw(&self, gw: u32) {
        self.gw.store(gw, Ordering::Release);
    }

    /// Both ends of a /31 are hosts, and a /32 has no directed broadcast.
    pub(crate) fn subnet_broadcast(&self, addr: u32) -> bool {
        let (mine, mask) = (self.ip(), self.mask());
        mine != 0 && mask != 0 && mask.count_zeros() >= 2 && addr == (mine | !mask)
    }

    /// What to ask ARP for to reach `dst`: the gateway of an additional
    /// route through this device, else its gateway when `dst` is off the
    /// subnet, and `dst` itself when it is on it.
    pub fn route_ip(&self, dst: u32) -> u32 {
        let (mask, gw) = (self.mask.load(Ordering::Acquire), self.gw.load(Ordering::Acquire));
        let connected = mask != 0 && self.ip() != 0 && (dst & mask) == (self.ip() & mask);
        if let Some(route) = self.eth_index().and_then(|index| crate::settings::route_for_dev(index, dst)) {
            if !connected || route.mask.count_ones() > mask.count_ones() {
                return route.gw;
            }
        }
        if connected || mask == 0 || gw == 0 {
            dst
        } else {
            gw
        }
    }

    /// What the device is known by outside this crate: where it is in the
    /// table, which `DeviceTable::by_handle` turns back into the device.
    pub(crate) fn handle(&self) -> usize {
        self as *const Device as usize
    }

    /// The table slot, for a service each device has one of.
    pub(crate) fn slot(&self) -> usize {
        (self as *const Device as usize - DEVICES.devices.as_ptr() as usize) / core::mem::size_of::<Device>()
    }
}

/* ---- transmitting ---- */

impl Device {
    /// The finished frames, released with the lock down and interrupts on.
    pub fn release_tx_done(&self) {
        for lane in 0..self.tx_lane_count.load(Ordering::Relaxed).max(1) {
            // Keep the lock only for the splice. FrameQueue's destructor
            // may free pages and must run after the guard is gone.
            let finished = self.tx[lane].lock().done.take();
            drop(finished);
        }
    }

    /// Called by a driver during probe or on an idle interface. Keep
    /// the ordinary ACK cadence and leave global TCP policy untouched.
    pub fn tune_tcp_queues(&self, enable: bool, spread: bool) -> Result<(), &'static str> {
        self.tx_balance.store(enable && spread, Ordering::Relaxed);
        self.ack.batch.store(enable, Ordering::Relaxed);
        self.gro.tune(enable)
    }

    fn active_tx_lanes(&self) -> usize {
        if self.tx_spread.get().is_some_and(|on| !on.load(Ordering::Relaxed)) {
            return 1;
        }
        self.tx_lane_count.load(Ordering::Relaxed).max(1)
    }

    /// Assign once, before the first SYN or SYN-ACK. Adjacent client
    /// and server ports can cancel each other in the ordinary flow hash.
    /// A change to balance affects only new connections.
    pub(crate) fn new_tcp_lane(&self) -> Option<usize> {
        if !self.tx_balance.load(Ordering::Relaxed) { return None; }
        let lanes = self.active_tx_lanes();
        (lanes > 1).then(|| self.tx_next.fetch_add(1, Ordering::Relaxed) % lanes)
    }

    fn submit_tx_impl(&self, mut frames: FrameQueue, keep: bool, tcp: bool, binding: Option<usize>) -> (usize, usize, FrameQueue) {
        if frames.is_empty() {
            return (0, 0, frames);
        }

        let lane_count = self.active_tx_lanes();
        let classify = |data: &[u8]| binding.filter(|&lane| lane < lane_count)
            .unwrap_or_else(|| flow_lane(data, lane_count));
        let release = kcore::cpu::interrupts_enabled();
        let mut pending = 0;
        let mut taken = 0;
        let mut queued = 0;
        while !frames.is_empty() {
            let lane = classify(frames.peek_bytes().unwrap_or(&[]));
            /* A panic report has to leave through here, and the lock it needs
             * may be held by a CPU that is never going to release it. Take it
             * if it is free and go on without it if it is not: the report is
             * worth more than the ring on a machine that is already dying. */
            let panic = kcore::klog::panic_active();
            let time = if panic { None } else { crate::txdiag::QUEUE.begin() };
            let mut guard = if panic {
                self.tx[lane].try_lock()
            } else {
                Some(self.tx[lane].lock())
            };

            let acquired = if time.is_some() { kcore::time::boot_time_ns() } else { 0 };
            let (full, count) = {
                let tx = match guard.as_mut() {
                    Some(guard) => &mut **guard,
                    None => unsafe { self.tx[lane].steal() },
                };
                let load = &self.tx_load[lane];
                // A full queue used to bypass flush altogether until the
                // next interrupt or timer tick, even with completions ready.
                if !panic && !tx.queue.is_empty() && frames.len() > TX_CAPACITY - tx.queue.len() {
                    load.retries.fetch_add(1, Ordering::Relaxed);
                    let old = tx.queue.len();
                    tx.flush(&self.tx_sent);
                    if tx.queue.len() < old { load.recovered.fetch_add(1, Ordering::Relaxed); }
                }
                let mut run_queued = 0;
                while tx.queue.len() < TX_CAPACITY {
                    let Some(bytes) = frames.peek_bytes() else { break };
                    if classify(bytes) != lane {
                        break;
                    }
                    // Classify and admit a group as one unit. Continuations
                    // contain only payload and must never be hashed as IP.
                    let n = frames.front_count();
                    if n > TX_CAPACITY - tx.queue.len() { break; }
                    let accepted = goes_anywhere(bytes);
                    for _ in 0..n {
                        let frame = frames.pop().expect("complete TX group");
                        if keep { self.count_tx(&frame); }
                        if accepted { tx.queue.push(frame); } else { tx.done.push(frame); }
                    }
                    taken += n;
                    if accepted {
                        queued += n;
                        run_queued += n;
                    } else {
                        self.tx_refused.fetch_add(n, Ordering::Relaxed);
                    }
                }
                let needed = frames.front_count();
                let full = needed > TX_CAPACITY - tx.queue.len();
                if run_queued != 0 {
                    tx.flush(&self.tx_sent);
                }
                load.observe(tx.queue.len());
                // TCP used to ask every lane for room, then split its
                // batch before the lock. Continue here if this flush made
                // room. A stalled driver must still terminate the loop.
                (full && (!tcp || needed > TX_CAPACITY - tx.queue.len()), run_queued)
            };
            let finished = if release {
                guard.as_mut().map(|g| g.done.take())
            } else {
                pending |= 1 << TX_TYPES[lane];
                None
            };
            if let Some(t) = time { t.finish(acquired, count); }

            let stop = full && !frames.is_empty();
            if stop && !keep {
                self.tx_load[lane].dropped.fetch_add(frames.len(), Ordering::Relaxed);
                self.tx_full.fetch_add(frames.len(), Ordering::Relaxed);
                if !release {
                    if let Some(g) = guard.as_mut() {
                        while let Some(frame) = frames.pop() {
                            g.done.push(frame);
                        }
                    }
                }
            }
            drop(guard);
            // Dropping the last reference may free pages.
            drop(finished);
            if stop { break; }
        }

        if pending != 0 {
            kcore::softirq::raise_mask(pending);
        }

        (taken, queued, frames)
    }

    /// Queue frames and ring the doorbell once for the lot. Takes every
    /// frame; answers how many were queued, the rest released.
    ///
    /// The caller has counted them -- `count_tx` -- on its way here: that is
    /// bookkeeping, and the section below is the narrowest one on the
    /// transmit path.
    pub fn submit_tx(&self, frames: FrameQueue) -> usize {
        let (_, queued, _) = self.submit_tx_impl(frames, false, false, None);
        queued
    }

    pub(crate) fn send_limit(&self) -> usize {
        self.tx_limit.load(Ordering::Relaxed)
    }

    /// One application's new segments, constructed while holding the
    /// same connection lock. Every group has the same IPv4 destination
    /// and tuple, so the first header classifies the entire batch.
    /// Leave mixed queues, ACKs and retransmissions on submit_tx_impl.
    pub(crate) fn submit_send(&self, mut frames: FrameQueue, binding: Option<usize>, unlock: impl FnOnce()) {
        let mode = self.tx_unlock.load(Ordering::Relaxed);
        if mode != 0 && frames.len() <= TX_CAPACITY && kcore::cpu::interrupts_enabled()
            && !kcore::klog::panic_active()
        {
            if let Some(first) = frames.peek_bytes().filter(|bytes| goes_anywhere(bytes)) {
                let lanes = self.active_tx_lanes();
                let lane = binding.filter(|&i| i < lanes).unwrap_or_else(|| flow_lane(first, lanes));
                let time = crate::txdiag::QUEUE.begin();
                let mut tx = self.tx[lane].lock();
                if tx.queue.is_empty() {
                    let acquired = if time.is_some() { kcore::time::boot_time_ns() } else { 0 };
                    let count = frames.len();
                    tx.queue = frames.take();
                    // The lane's IRQ guard also keeps preemption disabled.
                    // Another writer may start building here, but cannot
                    // submit ahead of this batch or change the driver's SQ.
                    let later = if mode == 2 {
                        unlock();
                        self.tx_early.fetch_add(1, Ordering::Relaxed);
                        None
                    } else {
                        self.tx_moved.fetch_add(1, Ordering::Relaxed);
                        Some(unlock)
                    };
                    tx.flush(&self.tx_sent);
                    self.tx_load[lane].observe(tx.queue.len());
                    let finished = tx.done.take();
                    if let Some(t) = time { t.finish(acquired, count); }
                    drop(tx);
                    drop(finished);
                    if let Some(release) = later { release(); }
                    return;
                }
            }
        }
        // Keep the connection locked for the whole ordinary path. A
        // full software queue can admit only a prefix and must retry
        // or account for all remaining groups before another writer.
        if mode != 0 { self.tx_fallback.fetch_add(1, Ordering::Relaxed); }
        self.submit_tcp(frames, binding);
        unlock();
    }

    pub(crate) fn submit_tcp(&self, frames: FrameQueue, binding: Option<usize>) {
        self.submit_tx_impl(frames, false, true, binding);
    }

    /// The same, but what finds no room is returned rather than released:
    /// how many frames were taken, how many of those queued, and the rest.
    /// Only the taken frames are counted by `count_tx`.
    pub fn submit_tx_some(&self, frames: FrameQueue) -> (usize, usize, FrameQueue) {
        self.submit_tx_impl(frames, true, false, None)
    }

    /// How many more frames the queue has room for right now: what a sender
    /// that would rather wait than lose asks before it builds a batch.
    pub fn tx_room(&self) -> usize {
        let lanes = self.active_tx_lanes();
        let mut room = 0;
        for lane in 0..lanes {
            room += TX_CAPACITY.saturating_sub(self.tx[lane].lock().queue.len());
        }
        room
    }

    pub(crate) fn tx_status(&self, mode: Option<&str>, out: &mut kcore::cmd::Output) {
        use core::fmt::Write;
        match mode {
            Some(m @ ("wait=on" | "wait=off")) => self.tx_wait.store(m == "wait=on", Ordering::Relaxed),
            Some(m @ ("balance=on" | "balance=off")) => self.tx_balance.store(m == "balance=on", Ordering::Relaxed),
            Some("unlock=off") => self.tx_unlock.store(0, Ordering::Relaxed),
            Some("unlock=move") => self.tx_unlock.store(1, Ordering::Relaxed),
            Some("unlock=early") => self.tx_unlock.store(2, Ordering::Relaxed),
            Some("limit=8") => self.tx_limit.store(8, Ordering::Relaxed),
            Some("limit=16") => self.tx_limit.store(16, Ordering::Relaxed),
            Some("limit=32") => self.tx_limit.store(32, Ordering::Relaxed),
            Some(_) => { out.set_status(2); let _ = writeln!(out, "usage: net tx <nic> [wait=on|wait=off|balance=on|balance=off|unlock=off|unlock=move|unlock=early|limit=8|limit=16|limit=32]"); return; }
            None => {}
        }
        let _ = writeln!(out, "wait={} capacity={} balance={} bindings={}",
            usize::from(self.tx_wait.load(Ordering::Relaxed)), TX_CAPACITY,
            usize::from(self.tx_balance.load(Ordering::Relaxed)), self.tx_next.load(Ordering::Relaxed));
        let _ = writeln!(out, "unlock={} limit={} moved={} early={} fallback={}",
            self.tx_unlock.load(Ordering::Relaxed), self.send_limit(), self.tx_moved.load(Ordering::Relaxed),
            self.tx_early.load(Ordering::Relaxed), self.tx_fallback.load(Ordering::Relaxed));
        for (i, q) in self.tx_load[..self.tx_lane_count.load(Ordering::Relaxed)].iter().enumerate() {
            let _ = writeln!(out, "q{i}_depth={} q{i}_peak={} q{i}_retry={} q{i}_recovered={} q{i}_drop={} q{i}_wait={} q{i}_exhausted={}",
                q.depth.load(Ordering::Relaxed), q.peak.load(Ordering::Relaxed), q.retries.load(Ordering::Relaxed),
                q.recovered.load(Ordering::Relaxed), q.dropped.load(Ordering::Relaxed), q.waits.load(Ordering::Relaxed),
                q.exhausted.load(Ordering::Relaxed));
        }
    }

    pub(crate) fn busy_tcp_lane(&self, binding: Option<usize>, src: u32, dst: u32, sport: u16, dport: u16) -> Option<usize> {
        if !self.tx_wait.load(Ordering::Relaxed) { return None; }
        let ports = u32::from(sport) | (u32::from(dport) << 16);
        let lanes = self.active_tx_lanes();
        let lane = binding.filter(|&lane| lane < lanes).unwrap_or_else(|| hashed_lane(src, dst, ports, lanes));
        (self.tx_load[lane].depth.load(Ordering::Relaxed) >= TX_CAPACITY / 2).then_some(lane)
    }

    /// Called only from an application send, with the TCP lock down.
    /// Never wait for a completion on an ACK, a timer, or the panic path.
    pub(crate) fn ease_tx(&self, lane: usize, attempt: usize) {
        let q = &self.tx_load[lane];
        q.waits.fetch_add(1, Ordering::Relaxed);
        self.drain_tx_lane(lane);
        if q.depth.load(Ordering::Relaxed) >= TX_CAPACITY / 2 {
            if attempt < 2 {
                kcore::task::yield_to_runnable();
            } else {
                kcore::task::sleep(kcore::time::Duration::from_nanos(125_000));
            }
        }
    }

    pub(crate) fn tx_exhausted(&self, lane: usize) {
        self.tx_load[lane].exhausted.fetch_add(1, Ordering::Relaxed);
    }

    /// One lane's transmit softirq: what a driver with nothing else to do owes.
    pub fn drain_tx_lane(&self, lane: usize) {
        let finished = {
            let mut guard = self.tx[lane].lock();
            if guard.reap || !guard.queue.is_empty() {
                guard.flush(&self.tx_sent);
                self.tx_load[lane].observe(guard.queue.len());
            }
            guard.done.take()
        };
        drop(finished);
    }

    /// A frame the caller built whole, copied into one of the device's and
    /// queued.
    pub fn send_raw(&self, data: &[u8]) -> bool {
        if data.is_empty() {
            return false;
        }

        let mut frame = match Frame::alloc_tx(data.len()) {
            Some(frame) => frame,
            None => return false,
        };
        if !frame.fill(data) {
            return false;
        }

        self.count_tx(&frame);
        let mut frames = FrameQueue::new();
        frames.push(frame);
        self.submit_tx(frames) == 1
    }

    /// One outgoing frame, counted by what it carries. Called where every
    /// driver's frames leave, so a driver with no classifier of its own is
    /// counted too.
    pub fn count_tx(&self, frame: &Frame) {
        let counters = self.tx_proto.here();
        let data = frame.bytes();

        if data.len() < ETH_HDR_LEN {
            counters.other.add(1);
            return;
        }

        match eth::ether_type(data) {
            ETH_TYPE_ARP => counters.arp.add(1),
            ETH_TYPE_IP if data.len() >= ETH_HDR_LEN + IP_HDR_LEN => {
                match ip::protocol(&data[ETH_HDR_LEN..]) {
                    IP_PROTO_ICMP => counters.icmp.add(1),
                    IP_PROTO_TCP => counters.tcp.add(frame.tcp_group()),
                    IP_PROTO_UDP => counters.udp.add(1),
                    _ => counters.other.add(1),
                }
            }
            _ => counters.other.add(1),
        }
    }
}

/// Whether a frame may leave the machine: anything but an IPv4 datagram to
/// an address no packet may go to (RFC 1122 3.2.1.3) -- "this network", a
/// loopback address, which must never appear outside a host, a reserved
/// one. Whatever builds such a datagram, it stops here.
fn goes_anywhere(data: &[u8]) -> bool {
    data.len() < ETH_HDR_LEN + IP_HDR_LEN
        || eth::ether_type(data) != ETH_TYPE_IP
        || crate::wire::deliverable(ip::dst(&data[ETH_HDR_LEN..]))
}

/// A flow's transmit lane. One connection never changes lane, so its packets
/// keep their order; different connections can be sent on different CPUs.
/// Non-IP and malformed frames take the first lane, as a one-queue NIC does.
fn flow_lane(data: &[u8], lanes: usize) -> usize {
    if lanes <= 1 || data.len() < ETH_HDR_LEN + IP_HDR_LEN || eth::ether_type(data) != ETH_TYPE_IP {
        return 0;
    }
    let packet = &data[ETH_HDR_LEN..];
    let header_len = ip::header_len(packet);
    if header_len < IP_HDR_LEN || header_len > packet.len() {
        return 0;
    }

    let protocol = ip::protocol(packet);
    let ports = if !ip::is_fragment(packet) && packet.len() >= header_len + 4
        && matches!(protocol, IP_PROTO_TCP | IP_PROTO_UDP)
    {
        crate::wire::be16(packet, header_len) as u32
            | (crate::wire::be16(packet, header_len + 2) as u32) << 16
    } else { 0 };
    hashed_lane(ip::src(packet), ip::dst(packet), ports, lanes)
}

fn hashed_lane(src: u32, dst: u32, ports: u32, lanes: usize) -> usize {
    if lanes <= 1 { return 0; }
    let mut hash = src ^ dst.rotate_left(16) ^ ports.rotate_left(11);
    hash ^= hash >> 16;
    hash = hash.wrapping_mul(0x045d_9f3b);
    hash ^= hash >> 16;
    (hash % lanes as u32) as usize
}

/* ---- receiving ---- */

impl Device {
    /// A whole harvest, under one acquisition rather than one per frame.
    /// Takes what there is room for; what is left in `frames` is the
    /// caller's still, to release once this returns -- with the lock down.
    pub fn enqueue_rx(&self, frames: &mut FrameQueue) -> usize {
        self.enqueue_rx_lane(0, frames)
    }

    fn enqueue_rx_lane(&self, lane: usize, frames: &mut FrameQueue) -> usize {
        let mut queue = self.rx[lane].lock();

        // A lane usually drained the previous harvest completely. Move
        // this list as a whole, leaving every frame's link intact.
        if queue.is_empty() && frames.len() <= RX_CAPACITY {
            let taken = frames.len();
            *queue = frames.take();
            self.rx_waiting[lane].store(taken, Ordering::Relaxed);
            return taken;
        }

        let mut taken = 0;
        while queue.len() < RX_CAPACITY {
            match frames.pop() {
                Some(frame) => queue.push(frame),
                None => break,
            }
            taken += 1;
        }
        self.rx_waiting[lane].store(queue.len(), Ordering::Relaxed);
        taken
    }

    /// The driver's turn: what the hardware has received, into this lane's
    /// receive queue.
    fn harvest(&self, rx: &mut RxContext) {
        if let Some(driver) = self.rx_driver.get() {
            let lane = rx.lane;
            driver.get(rx).process(&mut RxQueue { dev: self, lane });
        }
    }

    /// The frames the receive queue has had no room for, so far.
    pub fn rx_full(&self) -> usize {
        self.rx_full.load(Ordering::Relaxed)
    }

    /// What the hardware has waiting, as a hint for the receive poll -- read
    /// without the lock, because it is a hint and not an invariant.
    pub fn rx_pending(&self) -> usize {
        self.rx_waiting.iter().map(|waiting| waiting.load(Ordering::Relaxed)).sum()
    }

    fn rx_pending_lane(&self, lane: usize) -> usize {
        self.rx_waiting[lane].load(Ordering::Relaxed)
    }

    /// Take the whole receive queue and dispatch it to the protocols.
    ///
    /// The queue is spliced in one go and dispatched with the lock down.
    /// Frames arrive one at a time but leave in a run, and taking the lock
    /// per frame -- with interrupts off -- was the top of the receive path in
    /// a profile at thirty-seven thousand packets a second.
    fn drain_rx_and_dispatch(&'static self, rx: &mut RxContext) {
        let mut batch = {
            let mut queue = self.rx[rx.lane].lock();
            self.rx_waiting[rx.lane].store(0, Ordering::Relaxed);
            queue.take()
        };

        /* Nothing arrived: no table to copy, no hold to take, no lock. The
         * drain runs on every softirq pass, most of which have no frames. */
        if batch.is_empty() {
            return;
        }

        /* Read once for the batch: the counters are per CPU, and the poll
         * that produced this batch does not migrate part way through it. */
        let counters = self.rx_proto.here();

        /* One look at the listener table for the whole batch. It was an
         * acquire and release per datagram -- with interrupts off, plus a
         * pair of atomics on the in-flight count -- which a profile put among
         * the top entries of the receive path. The table has a few slots and
         * changes when a server starts or stops, so copying it per batch
         * costs nothing and the copy is good for the length of one.
         *
         * The in-flight count is raised once for the batch and dropped at the
         * end, which is what lets an unlisten wait for callbacks to finish
         * before its caller frees their context. */
        let mut listeners = [NO_LISTENER; MAX_LISTENERS];
        let count = {
            let table = self.listeners.lock();
            let count = table.count;
            listeners[..count].copy_from_slice(&table.table[..count]);
            if count != 0 {
                self.listener_in_flight.fetch_add(1, Ordering::AcqRel);
            }
            count
        };
        let listeners = &listeners[..count];

        let mut seen = 0;
        let mut seen_bytes = 0;
        let interval = self.gro.interval();
        let limit = crate::tcp::rx_limit();
        while let Some(frame) = batch.pop() {
            seen += 1;
            seen_bytes += frame.len();
            // Test every candidate, including lookahead. Both sides of
            // NAT need ordinary dispatch even for a local destination.
            // Never hold a TCP lock across a callback.
            if limit > 1 && !batch.is_empty() && self.local_tcp(frame.bytes()) {
                let (count, extra) = if interval == 0 {
                    self.tcp_batch::<{ crate::tcp::RX_GROUP }>(frame, &mut batch, 0, rx.lane)
                } else {
                    self.tcp_batch::<{ crate::tcp::gro::MAX_FRAMES }>(frame, &mut batch, interval, rx.lane)
                };
                seen += count - 1;
                seen_bytes += extra;
                counters.tcp.add(count);
                continue;
            }
            self.dispatch_one(counters, &frame, listeners, rx);
            /* The receive path's reference goes here. A listener that kept
             * the frame took one of its own. */
            drop(frame);
        }
        self.rx_seen.add(seen, seen_bytes);
        let lane_seen = self.rx_lane_seen.here();
        lane_seen.frames[rx.lane].add(seen);
        lane_seen.bytes[rx.lane].add(seen_bytes);

        /* The batch is dispatched: a listener that answers from here hands
         * its replies over now, together. Still inside the in-flight count,
         * so an unlisten waiting on it knows they have gone. */
        for listener in listeners {
            if let Some(Sink::Callback { batch_end: Some(batch_end), ctx, .. }) = listener.sink {
                batch_end(ctx as *mut u8, rx.lane);
            }
        }

        if count != 0 {
            self.listener_in_flight.fetch_sub(1, Ordering::AcqRel);
        }
    }

    fn tcp_batch<const N: usize>(&'static self, first: Frame, batch: &mut FrameQueue, interval: usize, lane: usize) -> (usize, usize) {
        let recycle = self.gro.recycle.lane(lane);
        let mut frames = [const { None }; N];
        frames[0] = Some(first.freeze_rx(recycle));
        let mut count = 1;
        let mut extra = 0;
        while count < N && batch.peek_bytes().is_some_and(|p| self.local_tcp(p)) {
            let next = batch.pop().expect("peeked RX packet");
            extra += next.len();
            frames[count] = Some(next.freeze_rx(recycle));
            count += 1;
        }
        crate::tcp::TCP.process_group::<N>(&self.as_nic(), &frames[..count], interval);
        if let Some(lane) = recycle { lane.put(&mut frames[..count]); }
        (count, extra)
    }

    fn local_tcp(&self, data: &[u8]) -> bool {
        data.len() >= ETH_HDR_LEN + IP_HDR_LEN && eth::ether_type(data) == ETH_TYPE_IP
            && ip::protocol(&data[ETH_HDR_LEN..]) == IP_PROTO_TCP
            && !crate::nat::active_on(self) && self.for_this_machine(data)
    }

    fn dispatch_one(
        &'static self, counters: &RxCounters, frame: &Frame, listeners: &[Listener],
        rx: &mut RxContext,
    ) {
        let data = frame.bytes();

        if data.len() < ETH_HDR_LEN {
            counters.drop.add(1);
            return;
        }

        let nic = self.as_nic();

        match eth::ether_type(data) {
            ETH_TYPE_ARP => {
                counters.arp.add(1);
                if let Some(arp) = crate::abi::arp_table() {
                    arp.process(&nic, data);
                }
                return;
            }
            ETH_TYPE_IP if data.len() >= ETH_HDR_LEN + IP_HDR_LEN => {}
            _ => {
                counters.other.add(1);
                counters.drop.add(1);
                return;
            }
        }

        /* A guest's packet for the world, or the world's answer to one: NAT's
         * to forward, and none of the protocols' business. */
        if crate::nat::intercept(self, data) {
            counters.nat.add(1);
            return;
        }

        /* The one place a packet is judged for this machine's protocols:
         * past here each of them may take the header as what it says. */
        if !self.for_this_machine(data) {
            counters.drop.add(1);
            return;
        }

        let packet = &data[ETH_HDR_LEN..];
        match ip::protocol(packet) {
            IP_PROTO_ICMP => {
                counters.icmp.add(1);
                if let Some(icmp) = crate::abi::icmp() {
                    icmp.process(&nic, data);
                }
            }
            IP_PROTO_TCP => {
                counters.tcp.add(1);
                crate::tcp::TCP.process_frame(&nic, frame);
            }
            IP_PROTO_UDP => {
                counters.udp.add(1);

                let ip_len = ip::header_len(packet);
                if ip_len == 0 || data.len() < ETH_HDR_LEN + ip_len + UDP_HDR_LEN {
                    return;
                }
                /* The datagram as its own length has it, within the packet,
                 * and its checksum right when it carries one: RFC 1122
                 * 4.1.3.4 has a datagram whose checksum is wrong dropped,
                 * and a listener -- a disk served over UDP, say -- has no
                 * other way to tell its bytes were changed on the way. */
                let datagram = &data[ETH_HDR_LEN + ip_len..ETH_HDR_LEN + ip::total_len(packet) as usize];
                if datagram.len() < UDP_HDR_LEN {
                    counters.drop.add(1);
                    return;
                }
                let udp_len = udp::length(datagram) as usize;
                if udp_len < UDP_HDR_LEN || udp_len > datagram.len()
                    || (crate::wire::be16(datagram, udp::CHECKSUM) != 0
                        && crate::wire::transport_checksum(IP_PROTO_UDP, ip::src(packet), ip::dst(packet),
                            &datagram[..udp_len]) != 0)
                {
                    counters.drop.add(1);
                    return;
                }
                let port = udp::dst_port(datagram);

                /* The callback ran under the listener lock -- with interrupts
                 * off -- on every datagram. On the CPU the NIC's interrupt
                 * targets, that held the card's own interrupt back for the
                 * length of every callback, and forbade the callback anything
                 * that might block. The listener was taken out under the lock
                 * above; it is called with the lock down, and the in-flight
                 * count keeps its context alive until it returns.
                 *
                 * The bytes are not looked at again from here: a listener
                 * that keeps the frame may answer in it where it lies. */
                for listener in listeners {
                    if listener.port != port {
                        continue;
                    }
                    /* A listener keeps the frame by taking a reference before
                     * it returns: the release after this is then not the last
                     * one. */
                    match listener.sink {
                        Some(Sink::Handler { handler }) => handler.on_frame(Lent(frame), rx),
                        Some(Sink::Callback { frame_cb, ctx, .. }) => {
                            frame_cb(ctx as *mut u8, frame.as_lent(), rx.lane)
                        }
                        None => {}
                    }
                    break;
                }
            }
            _ => {
                counters.other.add(1);
                counters.drop.add(1);
            }
        }
    }
}

impl Device {
    /// Whether an IPv4 packet is one for this machine's own protocols (RFC
    /// 1122 3.2.1): a header that says what it is -- version 4, its length
    /// inside the packet and the packet inside the frame, its checksum
    /// right; the whole of a datagram, there being no reassembly here to
    /// make a fragment anybody's; from an address a packet can come from --
    /// not nobody, not a broadcast or a multicast group, not the loopback
    /// net, not this machine itself -- and to one of this machine's, or to
    /// everyone on the device's link. The protocols past it take the header
    /// as what it says: without it they answered a packet from 0.0.0.0 or
    /// from a broadcast address, and answered as whatever address a packet
    /// was sent to, the machine's or not.
    ///
    /// The one exception is a DHCP server's answer to a device with no
    /// address yet, which may be sent to the address it is offering.
    fn for_this_machine(&self, data: &[u8]) -> bool {
        let packet = &data[ETH_HDR_LEN..];
        let ihl = ip::header_len(packet);
        let total = ip::total_len(packet) as usize;
        if ip::version(packet) != 4 || ihl == 0 || ihl > packet.len() || total < ihl || total > packet.len() {
            return false;
        }
        if crate::wire::checksum(&packet[..ihl]) != 0 || ip::is_fragment(packet) {
            return false;
        }

        let (src, dst) = (ip::src(packet), ip::dst(packet));
        let nobodys = src == 0 || src >> 24 == 127 || src >= 0xE000_0000;
        if nobodys || self.subnet_broadcast(src) || DEVICES.is_local(src) {
            return false;
        }

        if dst == 0xFFFF_FFFF || self.subnet_broadcast(dst) || DEVICES.is_local(dst) {
            return true;
        }
        self.ip() == 0 && ip::protocol(packet) == IP_PROTO_UDP && total >= ihl + UDP_HDR_LEN
            && udp::dst_port(&packet[ihl..]) == crate::dhcp::CLIENT_PORT
    }
}

/* ---- listeners ---- */

impl Device {
    pub(crate) fn tcp_bulk(&self) -> usize {
        self.tcp_bulk.get().map_or(0, |limit| limit.load(Ordering::Relaxed))
    }

    pub(crate) fn tcp_tx_checksum(&self) -> bool {
        self.tcp_tx_checksum.get().is_some_and(|flag| flag.load(Ordering::Relaxed))
    }

    /// The receive queue's node as reported by its driver at boot.
    /// Only a permanently polled driver with a running local worker
    /// can restrict background passes to its DMA node. Explicit sends,
    /// IRQ-driven devices and panic flushes keep their normal path.
    pub fn use_local_poller(&self) {
        if self.rx_node().is_some() { self.node_poll.store(true, Ordering::Release); }
    }

    pub fn poll_node(&self) -> Option<usize> {
        if self.node_poll.load(Ordering::Acquire) { self.rx_node() } else { None }
    }

    fn poll_here(&self) -> bool {
        self.poll_node().is_none_or(|node| kcore::numa::cpu_node(kcore::cpu::id()) == node
            || kcore::klog::panic_active())
    }

    pub(crate) fn rx_node(&self) -> Option<usize> {
        self.rx_node.get().copied()
    }

    /// This device as what this crate's services hold.
    pub(crate) fn as_nic(&'static self) -> crate::nic::Nic {
        crate::nic::Nic::of(self)
    }

    /// Every UDP datagram to `port`, to a listener. Never takes a port from
    /// whoever has it.
    fn listen(&self, port: u16, key: usize, sink: Sink) -> Result<(), ListenError> {
        if port == 0 {
            return Err(ListenError::Invalid);
        }

        let mut listeners = self.listeners.lock();
        /* Under the same lock as unlisten_range. Either the sweep sees
         * this entry or its module has already closed registration. */
        if let Sink::Callback { frame_cb, batch_end, .. } = sink {
            if ffi::system::kernel_module_unloading_at(frame_cb as usize) != 0 ||
                batch_end.is_some_and(|f| ffi::system::kernel_module_unloading_at(f as usize) != 0) {
                return Err(ListenError::Invalid);
            }
        }
        let count = listeners.count;

        if listeners.table[..count].iter().any(|listener| listener.port == port) {
            return Err(ListenError::PortTaken);
        }
        if count >= MAX_LISTENERS {
            return Err(ListenError::TableFull);
        }

        listeners.table[count] = Listener { port, key, sink: Some(sink) };
        listeners.count = count + 1;
        Ok(())
    }

    /// A service of this crate on `port`: the key to `unlisten_udp` it by.
    pub(crate) fn listen_handler(
        &self, port: u16, handler: &'static dyn UdpHandler,
    ) -> Result<usize, ListenError> {
        /* Where the handler is: what no other listener's key can be. */
        let key = handler as *const dyn UdpHandler as *const () as usize;
        self.listen(port, key, Sink::Handler { handler })?;
        Ok(key)
    }

    /// A module's callback on `port`, handed the frame as a word; `ctx` is
    /// its key.
    fn listen_callback(
        &self, port: u16, frame_cb: extern "C" fn(ctx: *mut u8, frame: usize, lane: usize),
        batch_end: Option<extern "C" fn(ctx: *mut u8, lane: usize)>, ctx: usize,
    ) -> Result<(), ListenError> {
        self.listen(port, ctx, Sink::Callback { frame_cb, batch_end, ctx })
    }

    /// Takes away the listener registered on the port with this key, and
    /// nobody else's. Returns once no call of it is still running, so the
    /// caller may free what it reaches.
    ///
    /// Task context only: a listener that unregistered itself from inside its
    /// own callback would wait here for itself.
    pub fn unlisten_udp(&self, port: u16, key: usize) {
        {
            let mut listeners = self.listeners.lock();
            let count = listeners.count;

            let found = listeners.table[..count]
                .iter()
                .position(|listener| listener.port == port && listener.key == key);
            if let Some(at) = found {
                listeners.table.copy_within(at + 1..count, at);
                listeners.table[count - 1] = NO_LISTENER;
                listeners.count = count - 1;
            }
        }

        /* No new dispatch can find it now; wait out any that took it before
         * the lock. The count covers every listener on the device, not just
         * this port -- the table is compacted on removal, so a per-slot count
         * would not stay with its slot -- and a callback is microseconds, so
         * waiting for a neighbour's costs nothing worth a second structure.
         * A callback that never returns made this a wait with no word: said
         * every ten seconds it lasts, as a join is. */
        let from = kcore::time::boot_time_ns();
        let mut said_at = from;
        while self.listener_in_flight.load(Ordering::Acquire) != 0 {
            kcore::task::sleep_ms(1);
            let now = kcore::time::boot_time_ns();
            if now.saturating_sub(said_at) >= WAIT_REPORT_NS {
                said_at = now;
                klog!(0, "net: {}: port {}'s unlisten has waited {} s for a listener's callback to return",
                      core::str::from_utf8(self.name()).unwrap_or("?"), port,
                      now.saturating_sub(from) / kcore::consts::NS_PER_SEC);
            }
        }
    }

    /// Every module callback whose code is in `lo..hi` -- a module's image,
    /// about to be freed -- taken off this device: the ports it had, in
    /// `ports`, and how many. Back once no call of one is still running, as
    /// `unlisten_udp` is. What a module that left a listener registered as
    /// it went would otherwise leave behind: a callback into pages the
    /// unload frees, called by the next datagram to its port. Task context.
    fn unlisten_range(&self, lo: usize, hi: usize, ports: &mut [u16; MAX_LISTENERS]) -> usize {
        let in_image = |code: usize| (lo..hi).contains(&code);
        let mut taken = 0;
        {
            let mut listeners = self.listeners.lock();
            let mut count = listeners.count;
            let mut at = 0;
            while at < count {
                let listener = listeners.table[at];
                let left = match listener.sink {
                    Some(Sink::Callback { frame_cb, batch_end, .. }) => {
                        in_image(frame_cb as usize) || batch_end.is_some_and(|f| in_image(f as usize))
                    }
                    _ => false,
                };
                if left {
                    ports[taken] = listener.port;
                    taken += 1;
                    listeners.table.copy_within(at + 1..count, at);
                    listeners.table[count - 1] = NO_LISTENER;
                    count -= 1;
                } else {
                    at += 1;
                }
            }
            listeners.count = count;
        }

        /* As `unlisten_udp`: no new dispatch finds them; one that took the
         * table before the lock is waited out. */
        if taken != 0 {
            while self.listener_in_flight.load(Ordering::Acquire) != 0 {
                kcore::task::sleep_ms(1);
            }
        }
        taken
    }

    /* ---- what the shell reports ---- */

    pub fn lane_stats(&self, lane: usize) -> (usize, usize) {
        let mut frames = 0;
        let mut bytes = 0;
        for slot in self.rx_lane_seen.iter() {
            frames += slot.frames[lane].get();
            bytes += slot.bytes[lane].get();
        }
        (frames, bytes)
    }

    pub fn stats(&self) -> Stats {
        let mut stats = Stats {
            tx_total: self.tx_sent.frames(),
            rx_total: self.rx_seen.frames(),
            tx_bytes: self.tx_sent.bytes(),
            rx_bytes: self.rx_seen.bytes(),
            tx_refused: self.tx_refused.load(Ordering::Relaxed),
            rx_full: self.rx_full.load(Ordering::Relaxed),
            tx_full: self.tx_full.load(Ordering::Relaxed),
            rx_drop: 0, rx_icmp: 0, rx_udp: 0, rx_tcp: 0, rx_arp: 0, rx_other: 0, rx_nat: 0,
            tx_icmp: 0, tx_udp: 0, tx_tcp: 0, tx_arp: 0, tx_other: 0,
        };

        for slot in self.rx_proto.iter() {
            stats.rx_icmp += slot.icmp.get();
            stats.rx_udp += slot.udp.get();
            stats.rx_tcp += slot.tcp.get();
            stats.rx_arp += slot.arp.get();
            stats.rx_other += slot.other.get();
            stats.rx_drop += slot.drop.get();
            stats.rx_nat += slot.nat.get();
        }
        for slot in self.tx_proto.iter() {
            stats.tx_icmp += slot.icmp.get();
            stats.tx_udp += slot.udp.get();
            stats.tx_tcp += slot.tcp.get();
            stats.tx_arp += slot.arp.get();
            stats.tx_other += slot.other.get();
        }
        stats
    }
}

/// What `net` prints per device.
pub struct Stats {
    pub tx_total: usize,
    pub rx_total: usize,
    /// The bytes of those frames, Ethernet header on
    pub tx_bytes: usize,
    pub rx_bytes: usize,
    /// Datagrams to an address no packet may go to, never sent.
    pub tx_refused: usize,
    /// Frames the receive queue had no room for, and the transmit queue,
    /// dropped
    pub rx_full: usize,
    pub tx_full: usize,
    pub rx_drop: usize,
    pub rx_icmp: usize,
    pub rx_udp: usize,
    pub rx_tcp: usize,
    pub rx_arp: usize,
    pub rx_other: usize,
    pub rx_nat: usize,
    pub tx_icmp: usize,
    pub tx_udp: usize,
    pub tx_tcp: usize,
    pub tx_arp: usize,
    pub tx_other: usize,
}

/* ---- the table of them ---- */

pub struct DeviceTable {
    devices: [Device; MAX_DEVICES],
    count: AtomicUsize,

    /// Whether the pass being dispatched is one a poll asked for
    poll_pending: AtomicUsize,
    rx_polls: AtomicUsize,
    rx_poll_work: AtomicUsize,
    rx_stalls: AtomicUsize,
    /// Which lanes' previous pass was a poll's, as a bitmask.
    last_pass_was_poll: AtomicUsize,
    handlers_registered: AtomicBool,
}

pub static DEVICES: DeviceTable = DeviceTable {
    devices: [const { Device::new() }; MAX_DEVICES],
    count: AtomicUsize::new(0),
    poll_pending: AtomicUsize::new(0),
    rx_polls: AtomicUsize::new(0),
    rx_poll_work: AtomicUsize::new(0),
    rx_stalls: AtomicUsize::new(0),
    last_pass_was_poll: AtomicUsize::new(0),
    handlers_registered: AtomicBool::new(false),
};

impl DeviceTable {
    pub fn count(&self) -> usize {
        self.count.load(Ordering::Acquire)
    }

    pub fn at(&'static self, index: usize) -> Option<&'static Device> {
        if index >= self.count() {
            return None;
        }
        Some(&self.devices[index])
    }

    pub fn find(&'static self, name: &[u8]) -> Option<&'static Device> {
        self.devices[..self.count()].iter().find(|dev| dev.name() == name)
    }

    pub fn find_eth(&'static self, index: usize) -> Option<&'static Device> {
        let mut name = [0u8; ETH_NAME_MAX];
        let len = Self::eth_name(&mut name, index);
        self.find(&name[..len])
    }

    /// The interface the settings give the default route, eth0 for the
    /// original one-interface configuration.
    pub fn default_device(&'static self) -> Option<&'static Device> {
        self.find_eth(crate::settings::default_index())
    }

    /// The most specific connected or additional route, then the configured
    /// default route. A connected route wins a tie of prefix lengths.
    pub fn route(&'static self, dst: u32) -> Option<&'static Device> {
        let connected = self.on_subnet(dst);
        if let Some(route) = crate::settings::route_for(dst) {
            let more_specific = connected.is_none_or(|dev| route.mask.count_ones() > dev.mask().count_ones());
            if more_specific {
                if let Some(dev) = self.find_eth(route.dev) {
                    return Some(dev);
                }
            }
        }
        connected.or_else(|| self.default_device())
    }

    /// The device whose subnet `dst` is on -- `hv0` for a guest of the
    /// hypervisor's -- or None when it is on none of them. The most specific
    /// subnet wins where two contain it.
    pub fn on_subnet(&'static self, dst: u32) -> Option<&'static Device> {
        self.devices[..self.count()].iter().filter(|dev| {
            let mask = dev.mask.load(Ordering::Acquire);
            mask != 0 && dev.ip() != 0 && dst & mask == dev.ip() & mask
        }).reduce(|best, dev| if dev.mask().count_ones() > best.mask().count_ones() { dev } else { best })
    }

    /// The device the default route is on, `not` aside: where NAT sends what
    /// is behind `not`. A multi-interface configuration never falls back to
    /// another uplink when its chosen one is not ready.
    pub fn uplink(&'static self, not: &Device) -> Option<&'static Device> {
        if let Some(dev) = self.default_device() {
            if !core::ptr::eq(dev, not) && dev.ip() != 0 && dev.gw() != 0 {
                return Some(dev);
            }
            if crate::settings::is_multi() {
                return None;
            }
        }
        self.devices[..self.count()].iter().find(|dev| {
            !core::ptr::eq(*dev, not) && dev.ip() != 0 && dev.gw() != 0
        })
    }

    /// Whether `addr` is one of this machine's own.
    pub fn is_local(&'static self, addr: u32) -> bool {
        addr != 0 && self.devices[..self.count()].iter().any(|dev| dev.ip() == addr)
    }

    /// The device a handle names: one of the table's, or none. A handle is
    /// the device's address, so this is a range check and a division -- and
    /// what makes a word from outside something that can be trusted.
    pub fn by_handle(&'static self, handle: usize) -> Option<&'static Device> {
        let base = self.devices.as_ptr() as usize;
        let offset = handle.checked_sub(base)?;
        if offset % core::mem::size_of::<Device>() != 0 {
            return None;
        }
        self.devices.get(offset / core::mem::size_of::<Device>())
    }

    /// A driver's device, from here on called: `tx` and `rx` are the two
    /// halves only `flush_tx` and `process_rx` touch, and become the
    /// device's. None when the table is full or the name will not do -- and
    /// then the halves are *leaked*, not dropped: the hardware has been told
    /// where those rings are and may be running on them, so the memory stays
    /// until the driver has quiesced it, which is after this returns.
    pub fn register<D: NetDriver>(
        &'static self, name: &str, mac: Mac, driver: &'static D, tx: D::Tx, rx: D::Rx,
    ) -> Option<&'static Device> {
        self.register_lanes(name, mac, driver, tx, alloc::vec![rx])
    }

    pub fn register_lanes<D: NetDriver>(
        &'static self, name: &str, mac: Mac, driver: &'static D, tx: D::Tx, rx: Vec<D::Rx>,
    ) -> Option<&'static Device> {
        self.register_queues(name, mac, driver, alloc::vec![tx], rx)
    }

    /// Up to four independent transmit and receive queues. A flow stays on
    /// one transmit lane, and different lanes may run on different CPUs.
    pub fn register_queues<D: NetDriver>(
        &'static self, name: &str, mac: Mac, driver: &'static D, tx: Vec<D::Tx>, rx: Vec<D::Rx>,
    ) -> Option<&'static Device> {
        assert!(!tx.is_empty() && tx.len() <= TX_LANES);
        assert!(!rx.is_empty() && rx.len() <= RX_LANES);
        let lane_count = tx.len();
        let receive_lanes = rx.len();
        /* Made before any lock is taken: nothing allocates under one. */
        let mut tx_states = tx.into_iter();
        let mut tx_halves: [Option<Box<dyn TxHalf>>; TX_LANES] = core::array::from_fn(|_| {
            tx_states.next().map(|state| Box::new(TxOf { driver, state }) as Box<dyn TxHalf>)
        });
        let mut rx_states = rx.into_iter();
        let rx_half = RxOwned::from_fn(|| {
            Box::new(RxOf { driver, state: rx_states.next() }) as Box<dyn RxHalf>
        });

        let dev = match self.claim(name, mac) {
            Some(dev) => dev,
            None => {
                core::mem::forget(tx_halves);
                core::mem::forget(rx_half);
                return None;
            }
        };

        /* Both halves in before the device can be found: the count below is
         * what the softirq passes walk, and the transmit path starts from a
         * device somebody was handed. */
        for lane in 0..TX_LANES {
            dev.tx[lane].lock().driver = tx_halves[lane].take();
        }
        dev.tx_lane_count.store(lane_count, Ordering::Release);
        if driver.recycles_rx() { dev.gro.recycle.register(receive_lanes); }
        if let Some(spread) = driver.tx_spread() {
            assert!(dev.tx_spread.set(spread).is_ok());
        }
        if let Some(limit) = driver.tcp_bulk() {
            assert!(dev.tcp_bulk.set(limit).is_ok());
        }
        if let Some(enabled) = driver.tcp_tx_checksum() {
            assert!(dev.tcp_tx_checksum.set(enabled).is_ok());
        }
        if let Some(node) = driver.receive_node() {
            assert!(dev.rx_node.set(node).is_ok());
            crate::tcp::prepare_local(node);
        }
        if dev.rx_driver.set(rx_half).is_err() {
            /* The slot was this registration's alone: see `claim`. */
            return None;
        }

        self.count.store(self.count() + 1, Ordering::Release);

        /* One handler per receive lane and one for transmit, dispatching to
         * every device. The types are this layer's: one somebody else holds
         * would leave work unrun, a network dead without a word. */
        if !self.handlers_registered.swap(true, Ordering::AcqRel) {
            if !kcore::softirq::register_for(kcore::softirq::TYPE_NET_RX, self, DeviceTable::process_all_rx) {
                panic!("net: the receive soft IRQ has a handler that is not the net layer's");
            }
            if !kcore::softirq::register_for(kcore::softirq::TYPE_NET_RX_1, self, DeviceTable::process_rx_lane_1) {
                panic!("net: receive lane 1 has a handler that is not the net layer's");
            }
            if !kcore::softirq::register_for(kcore::softirq::TYPE_NET_RX_2, self, DeviceTable::process_rx_lane_2) {
                panic!("net: receive lane 2 has a handler that is not the net layer's");
            }
            if !kcore::softirq::register_for(kcore::softirq::TYPE_NET_RX_3, self, DeviceTable::process_rx_lane_3) {
                panic!("net: receive lane 3 has a handler that is not the net layer's");
            }
            if !kcore::softirq::register_for(
                kcore::softirq::TYPE_NET_TX, self, DeviceTable::process_all_tx) {
                panic!("net: the transmit soft IRQ ({}) has a handler that is not the net layer's",
                    kcore::softirq::TYPE_NET_TX);
            }
            if !kcore::softirq::register_for(
                kcore::softirq::TYPE_NET_TX_1, self, DeviceTable::process_tx_lane_1) {
                panic!("net: transmit lane 1 has a handler that is not the net layer's");
            }
            if !kcore::softirq::register_for(
                kcore::softirq::TYPE_NET_TX_2, self, DeviceTable::process_tx_lane_2) {
                panic!("net: transmit lane 2 has a handler that is not the net layer's");
            }
            if !kcore::softirq::register_for(
                kcore::softirq::TYPE_NET_TX_3, self, DeviceTable::process_tx_lane_3) {
                panic!("net: transmit lane 3 has a handler that is not the net layer's");
            }
        }

        klog!(0, "net: {} registered, mac {:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}",
            core::str::from_utf8(dev.name()).unwrap_or("?"),
            mac[0], mac[1], mac[2], mac[3], mac[4], mac[5]);
        Some(dev)
    }

    /// The next slot, named. Registration is boot's, one driver at a time.
    fn claim(&'static self, name: &str, mac: Mac) -> Option<&'static Device> {
        /* A name a device has already is no name for another: a module's
         * virtual NIC opened as `eth0` was registered beside the real one,
         * and a lookup by the name found whichever came first */
        if !Self::name_will_do(name) || self.named(name) {
            return None;
        }

        let index = self.count();
        if index >= MAX_DEVICES {
            return None;
        }
        let dev = &self.devices[index];
        if dev.used.swap(true, Ordering::AcqRel) {
            return None;
        }

        let mut bytes = [0u8; NAME_MAX];
        bytes[..name.len()].copy_from_slice(name.as_bytes());
        let identity = Identity { name: bytes, name_len: name.len(), mac };
        if dev.identity.set(identity).is_err() {
            return None;
        }
        Some(dev)
    }

    fn name_will_do(name: &str) -> bool {
        !name.is_empty() && name.len() < NAME_MAX && !name.as_bytes().contains(&0)
    }

    /// Whether a device is called `name`.
    fn named(&'static self, name: &str) -> bool {
        self.devices[..self.count()].iter().any(|dev| dev.name() == name.as_bytes())
    }

    /// The lowest `ethN` no device in the table is called yet, written into
    /// `buf`: the name a NIC driver registers under. Asked of the table, not
    /// of a count of the driver's own, which is what keeps a machine with
    /// two kinds of NIC from having both claim `eth0` -- the second refused
    /// by `register` and the card missing. Boot registers one driver at a
    /// time, so the name is still free when the driver registers with it.
    /// None when every `ethN` the table could hold is taken.
    pub fn free_eth_name<'b>(&'static self, buf: &'b mut [u8; ETH_NAME_MAX]) -> Option<&'b str> {
        let mut found = None;
        for n in 0..MAX_DEVICES {
            let len = Self::eth_name(buf, n);
            let taken = self.devices[..self.count()].iter().any(|dev| dev.name() == &buf[..len]);
            if !taken {
                found = Some(len);
                break;
            }
        }
        core::str::from_utf8(&buf[..found?]).ok()
    }

    /// `ethN` into `buf`, N in decimal; its length.
    fn eth_name(buf: &mut [u8; ETH_NAME_MAX], n: usize) -> usize {
        const PREFIX: &[u8] = b"eth";
        const DECIMAL: usize = 10;
        buf[..PREFIX.len()].copy_from_slice(PREFIX);
        let mut len = PREFIX.len();
        if n >= DECIMAL {
            buf[len] = b'0' + (n / DECIMAL % DECIMAL) as u8;
            len += 1;
        }
        buf[len] = b'0' + (n % DECIMAL) as u8;
        len + 1
    }

    /// Whether `register` would take a device called `name` now: a name
    /// that will do, no device called so already, and room in the table. A
    /// look, not a hold -- what a caller that has to make its driver
    /// `'static`, for good, before it may register asks first
    /// (`vnic::make`).
    pub fn would_take(&'static self, name: &str) -> bool {
        Self::name_will_do(name) && self.count() < MAX_DEVICES && !self.named(name)
    }

    /// The first receive lane, kept under the original softirq's name.
    pub fn process_all_rx(&'static self) {
        self.process_rx_lane(0);
    }

    pub fn process_rx_lane_1(&'static self) {
        self.process_rx_lane(1);
    }

    pub fn process_rx_lane_2(&'static self) {
        self.process_rx_lane(2);
    }

    pub fn process_rx_lane_3(&'static self) {
        self.process_rx_lane(3);
    }

    /// One receive lane: harvest its queue on every device, then dispatch
    /// what it harvested. A lane's soft IRQ type is serial; lanes run apart.
    fn process_rx_lane(&'static self, lane: usize) {
        let bit = 1 << lane;
        let polled = self.poll_pending.fetch_and(!bit, Ordering::AcqRel) & bit != 0;
        let mut pending = 0;
        let mut rx = RxContext { lane };

        for dev in self.devices[..self.count()].iter() {
            if !dev.poll_here() { continue; }
            dev.harvest(&mut rx);
            /* After the harvest, before the dispatch: what the hardware had
             * waiting. */
            pending += dev.rx_pending_lane(lane);
            dev.drain_rx_and_dispatch(&mut rx);
        }

        let previous = self.last_pass_was_poll.load(Ordering::Acquire);
        if polled && pending != 0 {
            self.rx_poll_work.fetch_add(1, Ordering::Relaxed);
            if previous & bit != 0 {
                self.rx_stalls.fetch_add(1, Ordering::Relaxed);
            }
        }
        self.last_pass_was_poll.fetch_and(!bit, Ordering::AcqRel);
        if polled {
            self.last_pass_was_poll.fetch_or(bit, Ordering::AcqRel);
        }
    }

    pub fn process_all_tx(&'static self) {
        self.process_tx_lane(0);
    }

    pub fn process_tx_lane_1(&'static self) {
        self.process_tx_lane(1);
    }

    pub fn process_tx_lane_2(&'static self) {
        self.process_tx_lane(2);
    }

    pub fn process_tx_lane_3(&'static self) {
        self.process_tx_lane(3);
    }

    fn process_tx_lane(&'static self, lane: usize) {
        for dev in self.devices[..self.count()].iter() {
            if dev.poll_here() { dev.drain_tx_lane(lane); }
        }
    }

    /// Look at the receive path without waiting to be asked.
    ///
    /// A driver whose only source of liveness is its own interrupt has no
    /// recovery from a lost one: a wakeup missed while the ring is full means
    /// nothing ever looks at that ring again -- which is how a bare metal
    /// machine goes permanently deaf while the rest of the kernel runs on.
    /// This is the fallback: a lost wakeup then costs a tick instead of the
    /// rest of the uptime.
    ///
    /// Only with `rxpoll=on`. It was a hypothesis about a driver stall, and
    /// on the machine it was meant for the stall came sooner with it on than
    /// off; and it has a cost. The tick that calls this is the BSP's, so
    /// under load the receive softirq runs on two CPUs in turn -- the BSP and
    /// the one the NIC's interrupt goes to -- with an IPI at every handover:
    /// on the AX41 a flood took 70% of each of two CPUs where it had taken
    /// one. The switch is here, not at the callers, because that is where it
    /// was once lost: it lived in the C++ function the tick called, and went
    /// with it. netload-test.py checks both ways.
    ///
    /// Raised only when the softirq is not already pending, so a pass this
    /// causes can be told from one an interrupt caused -- which is what makes
    /// the stall count evidence rather than a guess.
    pub fn poll_rx(&'static self) {
        if !kcore::net::rx_poll_on() || self.count() == 0 {
            return;
        }
        for (lane, &typ) in RX_TYPES.iter().enumerate() {
            if kcore::softirq::is_pending(typ) {
                /* An interrupt has already asked; leave it to say so. */
                continue;
            }
            self.rx_polls.fetch_add(1, Ordering::Relaxed);
            self.poll_pending.fetch_or(1 << lane, Ordering::AcqRel);
            kcore::softirq::raise(typ);
        }
    }

    pub fn poll_counts(&self) -> (usize, usize, usize) {
        (self.rx_polls.load(Ordering::Relaxed),
         self.rx_poll_work.load(Ordering::Relaxed),
         self.rx_stalls.load(Ordering::Relaxed))
    }
}

/* ---- what a module calls ----
 *
 * A module is linked on its own and binds these by name (`kcore::net` is
 * their wrapper); drivers and this crate's services call the device itself.
 * A device crosses as a word -- its address -- and `by_handle` is what makes
 * a word from outside a device again: one of the table's, or nothing. So
 * these take any word at all. What they cannot check is a *frame's* word,
 * and the ones that take frames say so. */

/// Frames that came across as words, as a queue -- at most a chunk's worth.
///
/// # Safety
/// Each is a frame reference the caller gives up, of a frame on no queue.
unsafe fn queue_of(handles: &[usize], each: impl Fn(&Frame)) -> FrameQueue {
    let mut frames = FrameQueue::new();
    for &handle in handles {
        if let Some(frame) = unsafe { Frame::from_handle(handle) } {
            each(&frame);
            frames.push(frame);
        }
    }
    frames
}

/// The device of that name, or 0.
///
/// # Safety
/// `name` points at `name_len` readable bytes.
#[no_mangle]
pub unsafe extern "C" fn kernel_net_find(name: *const u8, name_len: usize) -> usize {
    if name.is_null() || name_len == 0 {
        return 0;
    }
    let name = unsafe { core::slice::from_raw_parts(name, name_len) };

    match DEVICES.find(name) {
        Some(dev) => dev.handle(),
        None => 0,
    }
}

#[no_mangle]
pub extern "C" fn kernel_net_ip(dev: usize) -> u32 {
    DEVICES.by_handle(dev).map_or(0, |dev| dev.ip())
}

/// # Safety
/// `out` takes six bytes.
#[no_mangle]
pub unsafe extern "C" fn kernel_net_mac(dev: usize, out: *mut u8) {
    let dev = match DEVICES.by_handle(dev) {
        Some(dev) => dev,
        None => return,
    };
    if out.is_null() {
        return;
    }
    let mac = dev.mac();
    unsafe { core::ptr::copy_nonoverlapping(mac.as_ptr(), out, mac.len()) };
}

#[no_mangle]
pub extern "C" fn kernel_net_udp_listen(
    dev: usize, port: u16, cb: extern "C" fn(ctx: *mut u8, frame: usize, lane: usize),
    batch_end: Option<extern "C" fn(ctx: *mut u8, lane: usize)>, ctx: *mut u8,
) -> i32 {
    let dev = match DEVICES.by_handle(dev) {
        Some(dev) => dev,
        None => return LISTEN_INVALID,
    };
    match dev.listen_callback(port, cb, batch_end, ctx as usize) {
        Ok(()) => LISTEN_OK,
        Err(ListenError::PortTaken) => LISTEN_PORT_TAKEN,
        Err(ListenError::TableFull) => LISTEN_TABLE_FULL,
        Err(ListenError::Invalid) => LISTEN_INVALID,
    }
}

#[no_mangle]
pub extern "C" fn kernel_net_udp_unlisten(dev: usize, port: u16, ctx: *mut u8) {
    if let Some(dev) = DEVICES.by_handle(dev) {
        dev.unlisten_udp(port, ctx as usize);
    }
}

/// Queues frames to transmit, one lock and one doorbell for the lot. Takes
/// every frame; answers how many were queued.
///
/// # Safety
/// `frames` points at `count` frame references the caller gives up.
#[no_mangle]
pub unsafe extern "C" fn kernel_net_submit_tx(
    dev: usize, frames: *const usize, count: usize,
) -> usize {
    if frames.is_null() || count == 0 {
        return 0;
    }
    let handles = unsafe { core::slice::from_raw_parts(frames, count) };
    let dev = DEVICES.by_handle(dev);

    let mut queued = 0;
    for chunk in handles.chunks(HANDLE_CHUNK) {
        match dev {
            Some(dev) => {
                let frames = unsafe { queue_of(chunk, |frame| dev.count_tx(frame)) };
                queued += dev.submit_tx(frames);
            }
            /* No such device: taken all the same, and released. */
            None => drop(unsafe { queue_of(chunk, |_| ()) }),
        }
    }
    queued
}

/// # Safety
/// `frames` points at `count` frame references the caller owns. Only the
/// first `taken` are given up; the rest stay the caller's for a retry.
#[no_mangle]
pub unsafe extern "C" fn kernel_net_submit_tx_some(
    dev: usize, frames: *const usize, count: usize,
) -> ffi::net::TxSome {
    let mut answer = ffi::net::TxSome { taken: 0, queued: 0 };
    if frames.is_null() || count == 0 {
        return answer;
    }
    let handles = unsafe { core::slice::from_raw_parts(frames, count) };
    let Some(dev) = DEVICES.by_handle(dev) else { return answer };
    for chunk in handles.chunks(HANDLE_CHUNK) {
        let frames = unsafe { queue_of(chunk, |_| ()) };
        let (taken, queued, mut left) = dev.submit_tx_some(frames);
        answer.taken += taken;
        answer.queued += queued;
        let done = taken == chunk.len();
        let mut at = taken;
        while let Some(frame) = left.pop() {
            let handle = frame.into_handle();
            debug_assert_eq!(chunk[at], handle);
            at += 1;
        }
        debug_assert_eq!(at, chunk.len());
        if !done {
            break;
        }
    }
    answer
}

#[no_mangle]
pub extern "C" fn kernel_net_tx_room(dev: usize) -> usize {
    DEVICES.by_handle(dev).map_or(0, |dev| dev.tx_room())
}

/// Where a frame to `ip` goes on the wire: `ip` itself on the device's
/// subnet, the gateway off it, as ARP answers for it. What a module that
/// builds its own frames needs before the first one, and cannot work out for
/// itself: the lease and the ARP table are the layer's. Task context -- a
/// miss sends a request and sleeps for the answer.
#[no_mangle]
pub extern "C" fn kernel_net_resolve(dev: usize, ip: u32) -> ffi::net::Resolved {
    let nobody = ffi::net::Resolved { found: 0, mac: [0; 6] };

    let (dev, arp) = match (DEVICES.by_handle(dev), crate::abi::arp_table()) {
        (Some(dev), Some(arp)) => (dev, arp),
        _ => return nobody,
    };
    let nic = dev.as_nic();
    match arp.resolve(&nic, nic.route_ip(ip)) {
        Some(mac) => ffi::net::Resolved { found: 1, mac },
        None => nobody,
    }
}

/// Whether the receive path is keeping up: what the load target prints once
/// a second, over the netconsole, for as long as a load runs.
#[no_mangle]
pub extern "C" fn kernel_net_rx_stats() -> ffi::net::RxStats {
    let (polls, work, stalls) = DEVICES.poll_counts();
    ffi::net::RxStats {
        pool_misses: crate::frame::POOL.alloc_misses() as u64,
        pool_in_flight: crate::frame::POOL.in_flight() as u64,
        rx_polls: polls as u64,
        rx_poll_work: work as u64,
        rx_stalls: stalls as u64,
    }
}

pub fn selftest() -> bool {
    if RX_TYPES.iter().any(|&typ| typ >= kcore::softirq::MAX_TYPES)
        || RX_TYPES.iter().enumerate().any(|(i, &typ)| RX_TYPES[..i].contains(&typ))
        || TX_TYPES.iter().any(|&typ| typ >= kcore::softirq::MAX_TYPES)
        || TX_TYPES.iter().enumerate().any(|(i, &typ)| TX_TYPES[..i].contains(&typ))
        || !kcore::net::selftest()
    {
        return false;
    }
    let owned = RxOwned::from_fn(|| 0usize);
    for lane in 0..RX_LANES {
        let mut rx = RxContext { lane };
        *owned.get(&mut rx) = lane + 17;
    }
    for lane in 0..RX_LANES {
        let mut rx = RxContext { lane };
        if *owned.get(&mut rx) != lane + 17 {
            return false;
        }
    }
    true
}

/// Look at the receive path without waiting to be asked. From the tick.
#[no_mangle]
pub extern "C" fn rust_net_poll_rx() {
    DEVICES.poll_rx();
}

/// The loader's, at a module's unload (`ModuleTable::take_down`), after its
/// exit: what of the module whose image is `lo..hi` is still registered with
/// this layer -- a UDP listener's callback on any device, a virtual NIC's
/// sink -- taken off, each said as the module's bug, and back once no call
/// of one is still running. Left as they were, the next datagram to the port
/// and the next frame out of the device called into the pages the unload
/// frees. Its commands, providers, mailboxes, timers and interrupt handlers
/// are swept beside this. Task context, no lock held.
///
/// # Safety
/// `name` points at `len` readable bytes, or is null: the module's name.
#[no_mangle]
pub unsafe extern "C" fn rust_net_close_range(lo: usize, hi: usize, name: *const u8, len: usize) {
    let name = if name.is_null() {
        "?"
    } else {
        core::str::from_utf8(unsafe { core::slice::from_raw_parts(name, len) }).unwrap_or("?")
    };

    for dev in DEVICES.devices[..DEVICES.count()].iter() {
        let mut ports = [0u16; MAX_LISTENERS];
        let taken = dev.unlisten_range(lo, hi, &mut ports);
        for port in &ports[..taken] {
            klog!(0, "module: {} left a UDP listener on {}:{} registered: taken off", name,
                core::str::from_utf8(dev.name()).unwrap_or("?"), port);
        }
    }
    crate::vnic::detach_range(lo, hi, name);

    /* What the module was handed by name rather than by its code: its TCP
     * listeners and connections, and NAT */
    let tcp = crate::abi::close_owned_by(name.as_bytes());
    if tcp != 0 {
        klog!(0, "module: {} left {} TCP listener(s) or connection(s) open: closed", name, tcp);
    }
    if crate::nat::disable_owned_in(lo, hi) {
        klog!(0, "module: {} left NAT on: turned off", name);
    }
}
