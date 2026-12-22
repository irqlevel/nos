//! A virtio network device, legacy PCI: a guest's `eth0`, over whatever
//! carries its frames (`Backend`) -- the module's switch.
//!
//! Its queues come in pairs, as legacy has them: 0 the driver fills with
//! buffers for what the device receives, 1 with what it sends. A guest of
//! more than one CPU is offered a pair for each, up to `MAX_PAIRS`, and a
//! control queue after them (`F_MQ`, `F_CTRL_VQ`), through which its driver
//! says how many it uses -- the first alone until it does: each queue its
//! own interrupt, which Linux gives each CPU its own of, so that what a CPU
//! sends it is told of on that CPU, and what comes for it is taken there. A
//! frame for the guest goes to the pair the guest last sent its flow from
//! -- virtio's automatic receive steering (`steer`) -- and one of a flow it
//! has not sent, by the flow's hash.
//!
//! Every frame either way comes
//! after the header legacy puts in front of it -- ten bytes, or twelve once
//! the driver takes mergeable buffers. What the guest sends may leave its
//! checksum to the device, and TCP over IPv4 may come as one send of up to
//! 64 KiB (`offload`): the backend carries such a send whole to a guest that
//! takes it so -- `GUEST_TSO4`, spread over as many of its buffers as it
//! needs -- and cuts it into frames for anyone else. A send is copied out and
//! handed to the backend before the notify returns; what the backend has for the guest is put into
//! its buffers each time round the run loop (`poll`) -- one frame held by the
//! device when the driver has posted none, so nothing is lost for want of a
//! buffer that is on its way. The one frame is the device's, not a queue's:
//! held for a pair whose ring is empty, it holds up the frames behind it for
//! the others, until that ring's refill -- which the device asked a notify
//! for -- or the driver's next say in how many pairs it uses.

use alloc::boxed::Box;
use alloc::vec::Vec;

use kcore::cpu::PreemptOff;
use kcore::trace::{VnetIoSpan, VnetIoStage};

use super::offload::{self, Offloads, Partial, Rx, Send as Sent, Takes, Tcp4, TxHeader};
use super::pci::Identity;
use super::virtio::{self, Asked, Broken, Queue, Raise, Room, Seg, Transport};
use crate::memory::GuestMemory;
use crate::{Error, Result};

/// What carries a guest's frames: where what it sends goes, and where what
/// it is to receive comes from.
pub trait Backend: Send {
    /// Whether the next guest send can be accepted without dropping it for
    /// want of room. Nothing may wait; a backend with no such limit is ready.
    fn tx_ready(&mut self) -> bool {
        true
    }
    /// A frame the guest sent, Ethernet header first.
    fn send(&mut self, frame: &[u8]);
    /// A frame whose checksum the guest left to finish: handed on so to a
    /// guest that takes checksums partial, and finished for anyone else --
    /// which the default does, then `send`.
    fn send_partial(&mut self, frame: &mut [u8], partial: Partial) {
        partial.complete(frame);
        self.send(frame);
    }
    /// A send of TCP over IPv4 the guest left to be cut, and that held up
    /// (`offload::check_tcp4`): carried whole to a guest that takes it so,
    /// and cut into frames for anyone else -- which the default does, a
    /// frame at a time through `send`.
    fn send_tcp4(&mut self, frame: &[u8], layout: Tcp4) {
        let mut seg = [0u8; MAX_FRAME];
        offload::segment_tcp4(frame, layout, &mut seg, &mut |f| self.send(f));
    }
    /// The next frame for the guest, into `buf` (`MAX_FRAME` bytes): its
    /// length, or None when there is none.
    fn recv(&mut self, buf: &mut [u8]) -> Option<usize>;
    /// The next frame for the guest as `recv`, and what it is (`Rx`): a
    /// frame whose checksum is left to finish, or a send carried whole, only
    /// to a device that has said its guest takes them (`takes`); `buf` is
    /// `offload::MAX_SEND` bytes. The default hands frames whole.
    fn recv_with(&mut self, buf: &mut [u8]) -> Option<(usize, Rx)> {
        self.recv(buf).map(|len| (len, Rx::Done))
    }
    /// As `recv_with`, with room for the device header at the front.
    /// The backend may exchange this allocation for another of the same
    /// size. The payload must begin at `HDR_MRG` in either case.
    fn recv_buffer(&mut self, buf: &mut Vec<u8>) -> Option<(usize, Rx)> {
        self.recv_with(&mut buf[HDR_MRG..])
    }
    /// What the guest's driver takes (`Takes`): until it says so again, a
    /// backend hands it nothing else.
    fn takes(&mut self, _takes: Takes) {}
    /// Until `until_ns` on the boot clock, a frame for the guest need not
    /// wake the CPU that does the device's work: the device looks for what
    /// came by then on its own (`Net::rx_due`), its receive interrupts held
    /// till then anyway (`Net::set_rx_moderation`). Nothing to do for a
    /// backend that wakes nobody.
    fn quiet_until(&mut self, _until_ns: u64) {}
}

/// A NIC's backend that stands in for its port, not had yet -- a
/// migration's new host's, until the handover gives it the port
/// (`Net::set_backend`): what is sent goes nowhere, and nothing comes.
pub struct Standin;

impl Backend for Standin {
    fn send(&mut self, _frame: &[u8]) {}
    fn recv(&mut self, _buf: &mut [u8]) -> Option<usize> {
        None
    }
}

/// Virtio's type for a network device.
const VIRTIO_TYPE: u16 = 1;
/// Network, Ethernet.
const CLASS: u32 = 0x02_00_00;
/// The header and the configuration below, rounded up.
pub const BAR_SIZE: u32 = 0x40;

const QUEUE_SIZE: u16 = 256;
/// The most queue pairs a NIC has: its MSI-X vectors -- the configuration's,
/// one a queue, and one the control queue may be given (`vectors`) -- in the
/// 32 a `Raise` carries, with room. A guest of more CPUs than that shares.
pub const MAX_PAIRS: u16 = 8;

/// A pair's receive queue and its transmit queue.
fn rx_queue(pair: u16) -> u16 {
    2 * pair
}

fn tx_queue(pair: u16) -> u16 {
    2 * pair + 1
}

/// The MSI-X entries a NIC of `pairs` queue pairs offers: the
/// configuration's, each queue's, and the control queue's.
pub fn vectors(pairs: u16) -> u16 {
    2 + 2 * pairs
}
/// The most chains taken off a queue in one pass: a queue's worth. A driver
/// cannot have more than that available at once, so such a pass takes all
/// that was there when it began; what is posted while it runs -- by the
/// guest's other CPUs, into descriptors the pass gave back -- is the next
/// pass's: the notify that comes with it, or the next round of the devices
/// (`poll`). Unbounded, a guest that kept a ring topped up from a second
/// CPU, by plain writes and no exit, held the CPU running the pass in the
/// host for good, the platform's lock with it (hv-fuzz's racing CPU).
const PASS: usize = QUEUE_SIZE as usize;

/// The most a transmit pass moves before it ends at its bound, the next
/// round going on with the rest (`more`), as a disk's pass does
/// (`blk::PASS_BYTES`): the frames it makes -- a send it cuts counted as the
/// frames it is cut into -- and the bytes it copies out of the guest's
/// memory, checked between chains. A pass runs under the platform's lock,
/// which the guest's other CPUs' port and MMIO accesses wait for: bounded in
/// chains alone, a ring of 256 sends of 64 KiB, each cut into 256 frames,
/// was 16 MiB copied and 65,536 frames switched for one notify. A ring's
/// worth of Linux's largest sends -- some fourteen of 64 KiB, with
/// scatter-gather, 644 frames -- is one pass still; one send past the bound
/// is the most a pass overshoots by.
pub const TX_PASS_FRAMES: usize = 1024;
pub const TX_PASS_BYTES: usize = 1 << 20;
/// How long a transmit pass waits before asking a full backend again.
const TX_RETRY_NS: u64 = kcore::consts::NS_PER_MS;

/// Features: the guest's checksums completed by the device, and checksums
/// left partial handed to it; a MAC address of the device's; sends of TCP
/// over IPv4 handed to it whole, and taken from it to cut; mergeable
/// receive buffers -- a frame spread over as many as it needs -- and a link
/// status. Each offload of TCP needs its direction's checksums: a send cut
/// or carried whole has them partial.
const F_CSUM: u32 = 1 << 0;
const F_GUEST_CSUM: u32 = 1 << 1;
/// The MTU the device tells its driver (`set_mtu`): a cluster network's,
/// smaller than Ethernet's, which Linux takes as its interface's.
const F_MTU: u32 = 1 << 3;
const F_MAC: u32 = 1 << 5;
const F_GUEST_TSO4: u32 = 1 << 7;
const F_HOST_TSO4: u32 = 1 << 11;
const F_MRG_RXBUF: u32 = 1 << 15;
const F_STATUS: u32 = 1 << 16;
/// A control queue, and queue pairs past the first: offered together, to a
/// guest of more than one CPU.
const F_CTRL_VQ: u32 = 1 << 17;
const F_MQ: u32 = 1 << 22;
/// What every NIC here offers, and the offloads on top (`set_offloads`).
/// EVENT_IDX among the first: a kick asked for on the transmit queue when
/// the device has sent every chain there was, and on the receive queue only
/// when a frame waits for buffers -- the driver's refills otherwise cost no
/// exit, the next frame taking what they posted.
const BASE_FEATURES: u32 = F_MAC | F_STATUS | virtio::F_EVENT_IDX;
const OFFLOADS: u32 = F_CSUM | F_GUEST_CSUM | F_GUEST_TSO4 | F_HOST_TSO4 | F_MRG_RXBUF;
const LINK_UP: u16 = 1;

/// The configuration: the MAC, the status, the most queue pairs, and the
/// MTU.
const CFG_MAC: usize = 0;
const CFG_STATUS: usize = 6;
const CFG_MAX_PAIRS: usize = 8;
const CFG_MTU: usize = 10;
const CFG_BYTES: usize = 12;

/* The control queue's commands: a class and a command, what goes with it,
 * and a byte the device answers in. Of them only multiqueue's -- how many
 * pairs the driver uses -- is offered; anything else is answered an error. */
const CTRL_HEADER: usize = 2;
const CTRL_MQ: u8 = 4;
const CTRL_MQ_VQ_PAIRS_SET: u8 = 0;
const CTRL_OK: u8 = 0;
const CTRL_ERR: u8 = 1;

/// Receive steering's table: by a flow's hash, the pair the guest last sent
/// the flow from, plus one -- 0 for none yet. Flows whose hashes meet share
/// a slot, the last to send having it.
const FLOWS: usize = 256;
const _: () = assert!(virtio::DEVICE_CONFIG_MSIX as usize + CFG_BYTES <= BAR_SIZE as usize,
                      "the configuration fits the BAR, MSI-X's header and all");

/// Legacy's header, before every frame either way: ten bytes, and two more
/// -- how many buffers a frame was spread over -- once the driver takes
/// mergeable buffers.
const HDR: usize = TxHeader::LEN;
pub const HDR_MRG: usize = HDR + 2;
/// The most buffers a frame is spread over: a whole send of 64 KiB in the
/// 1,500-odd bytes Linux posts at the least, with room. A frame they would
/// not hold is dropped rather than wait for good.
const MAX_MERGE: u16 = 64;
/// The longest frame either way: Ethernet's, less the FCS.
pub const MAX_FRAME: usize = offload::MAX_FRAME;
const MIN_FRAME: usize = 14;

/// What the device has done, for a report.
#[derive(Clone, Copy, Default)]
pub struct Stats {
    /// Frames sent and received -- a send of TCP up to 64 KiB counted as the
    /// frames it is cut into, and one received whole as one.
    pub sent: u64,
    pub received: u64,
    /// Sends of TCP up to 64 KiB, cut for their receivers or carried
    /// whole; and those received whole.
    pub large: u64,
    pub whole: u64,
    /// Sent frames that were not frames: too short, or longer than was
    /// offered.
    pub dropped: u64,
    /// The driver's notifies, to send and to receive -- each an exit -- and
    /// the interrupts raised for each queue: what EVENT_IDX spares.
    pub tx_notifies: u64,
    pub rx_notifies: u64,
    pub tx_interrupts: u64,
    pub rx_interrupts: u64,
    /// The control queue's commands, and those answered with an error.
    pub commands: u64,
    pub refused: u64,
    /// Transmit passes that ended at their bound on the frames or the bytes
    /// they moved (`TX_PASS_FRAMES`, `TX_PASS_BYTES`).
    pub cut: u64,
}

pub struct Net {
    transport: Transport,
    backend: Box<dyn Backend>,
    mac: [u8; 6],
    segs: Vec<Seg>,
    single: Vec<(u16, Seg)>,
    /// A send, header included: a frame, or up to 64 KiB of TCP.
    tx_buf: Vec<u8>,
    /// The header and the frame behind it -- or a send carried whole --
    /// what goes into the guest's buffers as it lies, the frame always at
    /// `HDR_MRG` and its header right in front of it.
    rx_buf: Vec<u8>,
    /// A frame in `rx_buf` still waiting for buffers: its length, and what
    /// it is.
    held: Option<(usize, Rx)>,
    /// What the backend was told the guest takes.
    told: Takes,
    /// Its queue pairs: how many it has, and how many the driver uses --
    /// the first alone until it says otherwise (`CTRL_MQ_VQ_PAIRS_SET`).
    pairs: u16,
    active: u16,
    /// Whether the offloads are offered (`set_offloads`), and the MTU told
    /// the driver, 0 for none (`set_mtu`).
    offloads: bool,
    mtu: u16,
    /// Receive steering (`FLOWS`).
    flows: [u8; FLOWS],
    /// Transmit passes that ended at their bound or found the backend full,
    /// a bit a pair: the next round of the devices goes on with them.
    tx_more: u32,
    /// When each pair may ask its backend again after it was full; zero for
    /// an ordinary pass due at once.
    tx_hold_until: [u64; MAX_PAIRS as usize],
    /// Receive interrupts, moderated (`set_rx_moderation`): no closer than
    /// this after the last -- 0, each at once; the next allowed at
    /// `rx_quiet_until`; and the pairs frames were delivered to since the
    /// last with none raised for them yet, a bit each, owed one then.
    rx_quiet_ns: u64,
    rx_quiet_until: u64,
    rx_owed: u32,
    broken: Option<Broken>,
    pub stats: Stats,
}

impl Net {
    /// A NIC of `pairs` queue pairs, 1 to `MAX_PAIRS` (clamped): past one,
    /// with a control queue after them.
    pub fn new(backend: Box<dyn Backend>, mac: [u8; 6], pairs: u16) -> Result<Net> {
        let pairs = pairs.clamp(1, MAX_PAIRS);
        let count = 2 * usize::from(pairs) + usize::from(pairs > 1);
        let mut queues = Vec::new();
        queues.try_reserve_exact(count).map_err(|_| Error::NoMemory)?;
        for _ in 0..count {
            queues.push(Queue::new(QUEUE_SIZE));
        }
        let mut segs = Vec::new();
        segs.try_reserve_exact(usize::from(QUEUE_SIZE)).map_err(|_| Error::NoMemory)?;
        let mut single = Vec::new();
        single.try_reserve_exact(usize::from(MAX_MERGE)).map_err(|_| Error::NoMemory)?;
        let mut tx_buf = Vec::new();
        tx_buf.try_reserve_exact(HDR_MRG + offload::MAX_SEND).map_err(|_| Error::NoMemory)?;
        tx_buf.resize(HDR_MRG + offload::MAX_SEND, 0);
        let mut rx_buf = Vec::new();
        rx_buf.try_reserve_exact(HDR_MRG + offload::MAX_SEND).map_err(|_| Error::NoMemory)?;
        rx_buf.resize(HDR_MRG + offload::MAX_SEND, 0);
        Ok(Net {
            transport: Transport::new(BASE_FEATURES | multiqueue(pairs) | OFFLOADS, queues),
            backend,
            mac,
            segs,
            single,
            tx_buf,
            rx_buf,
            held: None,
            told: Takes::default(),
            pairs,
            offloads: true,
            mtu: 0,
            active: 1,
            flows: [0; FLOWS],
            tx_more: 0,
            tx_hold_until: [0; MAX_PAIRS as usize],
            rx_quiet_ns: 0,
            rx_quiet_until: 0,
            rx_owed: 0,
            broken: None,
            stats: Stats::default(),
        })
    }

    /// Its queue pairs, and how many of them the driver uses.
    pub fn queue_pairs(&self) -> (u16, u16) {
        (self.pairs, self.active)
    }

    pub fn identity() -> Identity {
        Identity {
            vendor: virtio::VENDOR,
            device: virtio::LEGACY_NET,
            revision: 0,
            class: CLASS,
            subsystem_vendor: virtio::VENDOR,
            subsystem: VIRTIO_TYPE,
        }
    }

    pub fn broken(&self) -> Option<Broken> {
        self.broken
    }

    /// Whether a queue of its has its rings copied (`Transport::rings_copied`).
    pub fn rings_copied(&self) -> bool {
        self.transport.rings_copied()
    }

    /// The offloads offered -- checksums and TCP's sends of up to 64 KiB,
    /// both ways, and mergeable buffers -- or not, the device as it was
    /// before them, for a guest to be measured or run without. Before the
    /// driver reads the features: at the guest's next boot otherwise.
    pub fn set_offloads(&mut self, on: bool) {
        self.offloads = on;
        self.offer();
    }

    /// The MTU the device tells its driver (`F_MTU`) -- a cluster network's,
    /// which a guest whose address is set on its command line has no other
    /// way to learn -- or 0, none: Ethernet's, as before it. Before the
    /// driver reads the features: at the guest's next boot otherwise.
    pub fn set_mtu(&mut self, mtu: u16) {
        self.mtu = mtu;
        self.offer();
    }

    /// The features offered, as the offloads and the MTU say.
    fn offer(&mut self) {
        self.transport.set_device_features(Self::features(self.pairs, self.offloads, self.mtu));
    }

    /// What a NIC of `pairs` offers, with its offloads or not, and an MTU
    /// told or not.
    fn features(pairs: u16, offloads: bool, mtu: u16) -> u32 {
        let mut f = BASE_FEATURES | multiqueue(pairs);
        if offloads {
            f |= OFFLOADS;
        }
        if mtu != 0 {
            f |= F_MTU;
        }
        f
    }

    /// The ranges its queues' rings are in (`Transport::rings`).
    pub fn rings(&self, out: &mut dyn FnMut(u64, u64)) {
        self.transport.rings(out);
    }

    /// What the driver made of it, for a VM's state (`vmstate`). Not a
    /// frame held for want of a buffer -- one lost, as on a wire -- nor the
    /// interrupts owed, which a restore gives anyway.
    pub fn save(&self) -> vmstate::Result<vmstate::Net> {
        let transport = self.transport.save().ok_or(vmstate::Error("no memory for a NIC's state"))?;
        Ok(vmstate::Net {
            transport, mac: self.mac, pairs: self.pairs, active: self.active, offloads: self.offloads, mtu: self.mtu,
            flows: self.flows, told: vmstate::Takes { partial: self.told.partial, whole: self.told.whole },
            broken: self.broken.map(Broken::code),
        })
    }

    /// Made what `s` says, on a NIC built with the same MAC and as many
    /// pairs -- its offloads and MTU as `s` has them -- its rings set up
    /// again in `mem` at `now`. Its first round sends what the driver had
    /// queued and the device not taken, and raises a receive interrupt for
    /// each pair it uses: one owed at the pause is not lost, and one more is
    /// nothing a driver minds.
    pub fn restore(&mut self, s: &vmstate::Net, mem: &GuestMemory, now: u64) -> vmstate::Result<()> {
        if s.mac != self.mac || s.pairs != self.pairs {
            return Err(vmstate::Error("a NIC of another MAC, or other queue pairs, than the one built here"));
        }
        if s.active == 0 || s.active > self.pairs || s.flows.iter().any(|&p| u16::from(p) > self.pairs) {
            return Err(vmstate::Error("a NIC using, or steering to, pairs it has not"));
        }
        if s.transport.device_features != Self::features(self.pairs, s.offloads, s.mtu) {
            return Err(vmstate::Error("a NIC offering other features than its offloads and MTU say"));
        }
        let broken = match s.broken {
            None => None,
            Some(c) => Some(Broken::from_code(c).ok_or(vmstate::Error("a ring broken in no way there is"))?),
        };
        self.offloads = s.offloads;
        self.mtu = s.mtu;
        self.offer();
        self.transport.restore(&s.transport, mem, now)?;
        self.active = s.active;
        self.flows = s.flows;
        self.broken = broken;
        self.held = None;
        let pairs = (1u32 << self.pairs) - 1;
        self.tx_more = pairs;
        self.tx_hold_until = [0; MAX_PAIRS as usize];
        self.rx_owed = (1u32 << self.active) - 1;
        self.rx_quiet_until = 0;
        self.told = Takes::default();
        self.tell(Takes { partial: s.told.partial, whole: s.told.whole });
        Ok(())
    }

    /// Its MAC, and the MTU it tells its driver.
    pub fn shape(&self) -> ([u8; 6], u16) {
        (self.mac, self.mtu)
    }

    /// Its held interrupts' time moved on by `delta` (`LinuxGuest::rebase`).
    pub fn shift(&mut self, delta: u64) {
        if self.rx_quiet_until != 0 {
            self.rx_quiet_until = self.rx_quiet_until.saturating_add(delta);
        }
    }

    /// `backend` in place of the one it was built over -- one that stood in
    /// until the NIC's port could be had, a migration's handover -- told
    /// what the guest takes, and how long its interrupts are held: the one
    /// it replaces, given back.
    pub fn set_backend(&mut self, backend: Box<dyn Backend>) -> Box<dyn Backend> {
        let old = core::mem::replace(&mut self.backend, backend);
        let told = core::mem::take(&mut self.told);
        self.tell(told);
        if self.rx_quiet_until != 0 {
            self.backend.quiet_until(self.rx_quiet_until);
        }
        old
    }

    /// Receive interrupts no closer than `ns` apart -- 0, as each frame
    /// comes -- as a real NIC's interrupt throttling has them. What arrives
    /// goes into the guest's buffers at once; its interrupt waits until the
    /// time since the last is up, and then one takes all that came. A frame
    /// after a quiet spell is interrupted for at once. Without it a guest
    /// that drains its ring faster than frames come takes an interrupt for
    /// every frame and acknowledges every one or two: two guests sending
    /// TCP through the switch exchanged five times the ACKs they did when
    /// halt polling held frames back by accident (docs/hypervisor.md).
    pub fn set_rx_moderation(&mut self, ns: u64) {
        self.rx_quiet_ns = ns;
    }

    /// When the device must be looked at again by its own round, if it is
    /// to keep what it promised its backend (`Backend::quiet_until`): the
    /// interrupt owed for what it delivered, and frames that came meanwhile
    /// and woke nobody. None when nothing is promised past `now`.
    pub fn rx_due(&self, now: u64) -> Option<u64> {
        (self.rx_quiet_until > now || self.rx_owed != 0).then_some(self.rx_quiet_until)
    }

    /// Until when its receive interrupts are held, as the last one raised
    /// left them: what has whoever does the device's rounds come back then,
    /// when it changes behind its back (`LinuxGuest::run`).
    pub fn rx_window(&self) -> u64 {
        self.rx_quiet_until
    }

    /// Whether a transmit pass has work left: the next round goes on with it
    /// when `due` says -- at once after a bound, after `TX_RETRY_NS` when the
    /// backend was full. A driver that kicks only when asked (EVENT_IDX)
    /// gives the device no other reason to come back.
    pub fn more(&self) -> bool {
        self.tx_more != 0
    }

    /// The next device round this NIC asks for, transmit retries and
    /// moderated receive interrupts included.
    pub fn due(&self, now: u64) -> Option<u64> {
        let mut due = self.rx_due(now);
        for pair in 0..self.pairs {
            if self.tx_more & (1 << pair) == 0 {
                continue;
            }
            let held = self.tx_hold_until[usize::from(pair)];
            let at = held.max(now);
            due = Some(due.map_or(at, |old| old.min(at)));
        }
        due
    }

    fn config(&self) -> [u8; CFG_BYTES] {
        let mut c = [0u8; CFG_BYTES];
        c[CFG_MAC..CFG_MAC + 6].copy_from_slice(&self.mac);
        c[CFG_STATUS..CFG_STATUS + 2].copy_from_slice(&LINK_UP.to_le_bytes());
        c[CFG_MAX_PAIRS..CFG_MAX_PAIRS + 2].copy_from_slice(&self.pairs.to_le_bytes());
        c[CFG_MTU..CFG_MTU + 2].copy_from_slice(&self.mtu.to_le_bytes());
        c
    }

    /// The pairs the driver may use, as it took the features: all of them
    /// with multiqueue, the first without.
    fn data_pairs(&self) -> u16 {
        if self.transport.driver_features() & F_MQ != 0 { self.pairs } else { 1 }
    }

    /// The control queue, when the driver took it: right after the pairs it
    /// may use.
    fn ctrl_queue(&self) -> Option<u16> {
        (self.transport.driver_features() & F_CTRL_VQ != 0).then(|| 2 * self.data_pairs())
    }

    /// Offer MSI-X, with a table of `entries`.
    pub fn offer_msix(&mut self, entries: u16) -> Option<()> {
        self.transport.offer_msix(entries)
    }

    /// Whether the function has MSI-X on, as its capability says now.
    pub fn set_msix_enabled(&mut self, on: bool) {
        self.transport.set_msix_enabled(on);
    }

    /// Whether it asserts its INTx line now: a level, for an IO-APIC's pin.
    pub fn line(&self) -> bool {
        self.transport.line()
    }

    /// A read of `size` bytes at `offset` in the BAR.
    pub fn io_read(&mut self, offset: u16, size: u8) -> u32 {
        let config = self.transport.config_offset();
        if offset < config {
            return self.transport.read(offset, size);
        }
        let c = self.config();
        let mut v = 0u32;
        for i in 0..u16::from(size) {
            if let Some(b) = c.get(usize::from(offset - config + i)) {
                v |= u32::from(*b) << (8 * i);
            }
        }
        v
    }

    /// A write of `size` bytes at `offset` in the BAR, at `now`, and the
    /// interrupts it leaves the device with.
    pub fn io_write(&mut self, offset: u16, size: u8, value: u32, mem: &GuestMemory, now: u64) -> Raise {
        if offset >= self.transport.config_offset() {
            return Raise::default();
        }
        match self.transport.write(offset, size, value, mem, now) {
            Asked::Notify(queue) if Some(queue) == self.ctrl_queue() => self.control(mem, now),
            Asked::Notify(queue) if queue < 2 * self.data_pairs() && queue % 2 == 1 => {
                self.stats.tx_notifies += 1;
                let _span = VnetIoSpan::new(VnetIoStage::TxNotify, 0, 0, 1, queue / 2, 0);
                self.send(mem, queue / 2, now)
            }
            /* Buffers posted for receiving: whatever is waiting can go. */
            Asked::Notify(queue) if queue < 2 * self.data_pairs() => {
                self.stats.rx_notifies += 1;
                self.deliver(mem, now)
            }
            Asked::Reset => {
                self.broken = None;
                self.held = None;
                self.active = 1;
                self.flows = [0; FLOWS];
                self.tx_more = 0;
                self.tx_hold_until = [0; MAX_PAIRS as usize];
                self.rx_owed = 0;
                self.tell(Takes::default());
                Raise::default()
            }
            _ => Raise::default(),
        }
    }

    /// What the driver has queued to send on `pair`, to the backend: a
    /// pass's worth -- a queue's chains, and the frames and bytes of
    /// `TX_PASS_FRAMES` and `TX_PASS_BYTES`.
    fn send(&mut self, mem: &GuestMemory, pair: u16, now: u64) -> Raise {
        let mut span = VnetIoSpan::new(VnetIoStage::TxPass, 0, 0, 0, pair, 0);
        let queue = tx_queue(pair);
        let bit = 1 << pair;
        self.tx_more &= !bit;
        if self.broken.is_some() {
            return Raise::default();
        }
        if now < self.tx_hold_until[usize::from(pair)] {
            self.tx_more |= bit;
            return Raise::default();
        }
        let mut sent = false;
        let mut left = PASS;
        let mut moved = Moved::default();
        loop {
            if left == 0 || moved.frames >= TX_PASS_FRAMES || moved.bytes >= TX_PASS_BYTES {
                if left != 0 {
                    self.stats.cut += 1;
                }
                self.tx_more |= 1 << pair;
                break;
            }
            left -= 1;
            let mut segs = core::mem::take(&mut self.segs);
            let Some(q) = self.transport.live(queue) else {
                /* No queue set up: nothing to send, and nothing to ask of
                 * its rings, which would be at page 0. */
                self.segs = segs;
                break;
            };
            /* Readiness and the whole send use one CPU's tunnel batch: a
             * migration in between would strand its remainder on the old one. */
            let _pinned = PreemptOff::take();
            if !self.backend.tx_ready() {
                self.segs = segs;
                self.tx_more |= bit;
                self.tx_hold_until[usize::from(pair)] = now.saturating_add(TX_RETRY_NS);
                break;
            }
            self.tx_hold_until[usize::from(pair)] = 0;
            let popped = q.pop(mem, &mut segs);
            let result = match popped {
                Ok(Some(head)) => {
                    moved = moved.and(self.transmit(mem, &segs, pair));
                    self.transport.live(queue).ok_or(Broken::Index).and_then(|q| q.push(mem, head, 0))
                }
                Ok(None) => {
                    self.segs = segs;
                    /* Every chain there was sent: a kick asked for the
                     * next, and what came before the ask sent now. */
                    match self.transport.live(queue).ok_or(Broken::Index).and_then(|q| q.ask_kick(mem)) {
                        Ok(true) => continue,
                        Ok(false) => break,
                        Err(e) => {
                            self.broken = Some(e);
                            break;
                        }
                    }
                }
                Err(e) => Err(e),
            };
            self.segs = segs;
            match result {
                Ok(()) => sent = true,
                Err(e) => {
                    self.broken = Some(e);
                    break;
                }
            }
        }
        span.set(u32::try_from(moved.bytes).unwrap_or(u32::MAX), u16::try_from(moved.frames).unwrap_or(u16::MAX));
        let wants = sent && self.transport.live(queue).map_or(false, |q| q.wants_interrupt(mem));
        if !wants {
            return Raise::default();
        }
        self.stats.tx_interrupts += 1;
        self.transport.interrupt(queue)
    }

    /// One chain the driver sent on `pair`: the header, then the frame -- or
    /// a send of TCP up to 64 KiB -- taken whole, its flow's frames for the
    /// guest steered to the pair from now on, and on to the backend as the
    /// header says (`offload::transmit`). What it moved: the bytes copied out
    /// of guest memory, and the frames made.
    fn transmit(&mut self, mem: &GuestMemory, segs: &[Seg], pair: u16) -> Moved {
        let features = self.transport.driver_features();
        let offloads = Offloads { csum: features & F_CSUM != 0, tso4: features & F_HOST_TSO4 != 0 };
        let hdr = if features & F_MRG_RXBUF != 0 { HDR_MRG } else { HDR };
        let most = if offloads.tso4 { hdr + offload::MAX_SEND } else { hdr + MAX_FRAME };
        let total: u64 = segs.iter().filter(|s| !s.write).map(|s| u64::from(s.len)).sum();
        let len = total as usize;
        if total < (hdr + MIN_FRAME) as u64 || total > most as u64 {
            self.stats.dropped += 1;
            return Moved::default();
        }
        let mut done = 0usize;
        for s in segs.iter().filter(|s| !s.write) {
            let n = s.len as usize;
            /* A buffer of no bytes has none to take, wherever it says it is. */
            let Some(at) = s.at(0) else { continue };
            if mem.read(at, &mut self.tx_buf[done..done + n]).is_err() {
                self.stats.dropped += 1;
                return Moved { frames: 0, bytes: done };
            }
            done += n;
        }
        if self.pairs > 1 {
            if let Some(hash) = flow(&self.tx_buf[hdr..len]) {
                self.flows[hash as usize % FLOWS] = (pair + 1) as u8;
            }
        }
        let Net { tx_buf, backend, stats, .. } = self;
        let mut header = [0u8; HDR];
        header.copy_from_slice(&tx_buf[..HDR]);
        let header = TxHeader::parse(&header);
        let mut span = VnetIoSpan::new(VnetIoStage::TxChain, 0,
            u32::try_from(len).unwrap_or(u32::MAX), 0, pair, 0);
        if span.active() {
            span.set_id(netwire::trace_id(&tx_buf[hdr..len]));
        }
        let frames = match offload::transmit(&header, &mut tx_buf[hdr..len], offloads) {
            Ok(Sent::Frame(frame, None)) => {
                backend.send(frame);
                1
            }
            Ok(Sent::Frame(frame, Some(partial))) => {
                backend.send_partial(frame, partial);
                1
            }
            Ok(Sent::Tcp4 { frame, layout }) => {
                let frames = layout.frames(frame.len() - layout.headers());
                stats.large += 1;
                backend.send_tcp4(frame, layout);
                frames
            }
            Err(_) => {
                stats.dropped += 1;
                0
            }
        };
        span.set(u32::try_from(done).unwrap_or(u32::MAX), u16::try_from(frames).unwrap_or(u16::MAX));
        stats.sent += frames as u64;
        Moved { frames, bytes: done }
    }

    /// A round of the device at `now`, each time round the run loop: what a
    /// transmit pass left at its bound sent, and what the backend has for
    /// the guest delivered -- and the interrupts that leaves the device
    /// with, a receive interrupt owed among them once its time is up.
    pub fn poll(&mut self, mem: &GuestMemory, now: u64) -> Raise {
        let mut raised = Raise::default();
        for pair in 0..self.pairs {
            if self.tx_more & (1 << pair) != 0 {
                raised = raised.or(self.send(mem, pair, now));
            }
        }
        raised.or(self.deliver(mem, now))
    }

    /// What the backend has for the guest, into the buffers the driver has
    /// posted -- a pass's worth -- and the interrupts that leaves the device
    /// with at `now`. What is left waits with the backend for the next round.
    fn deliver(&mut self, mem: &GuestMemory, now: u64) -> Raise {
        if self.broken.is_some() || !self.transport.ready(rx_queue(0)) {
            /* A queue taken down, or a ring the device stopped following,
             * is owed nothing: kept owing, it would be due for good, and
             * the round that looks at it run without a pause (hv-fuzz
             * found it). Nor does it take sends whole. */
            self.rx_owed = 0;
            self.tell(Takes::default());
            return Raise::default();
        }
        let features = self.transport.driver_features();
        let merged = features & F_MRG_RXBUF != 0;
        let takes = Takes {
            partial: features & F_GUEST_CSUM != 0,
            whole: features & (F_GUEST_TSO4 | F_GUEST_CSUM) == F_GUEST_TSO4 | F_GUEST_CSUM,
        };
        self.tell(takes);
        let hdr = if merged { HDR_MRG } else { HDR };
        let start = HDR_MRG - hdr;
        for _ in 0..PASS {
            let (len, rx) = match self.held {
                Some(h) => h,
                None => match self.backend.recv_buffer(&mut self.rx_buf) {
                    Some((len, Rx::Done)) if (MIN_FRAME..=MAX_FRAME).contains(&len) => (len, Rx::Done),
                    Some((len, Rx::Partial(p))) if (MIN_FRAME..=MAX_FRAME).contains(&len) => {
                        if takes.partial {
                            (len, Rx::Partial(p))
                        } else {
                            /* Its checksum finished here for a driver that
                             * takes none partial, whoever handed it over. */
                            p.complete(&mut self.rx_buf[HDR_MRG..HDR_MRG + len]);
                            (len, Rx::Done)
                        }
                    }
                    Some((len, Rx::Whole(t))) if takes.whole && (t.headers()..=offload::MAX_SEND).contains(&len) => {
                        (len, Rx::Whole(t))
                    }
                    Some(_) => {
                        self.stats.dropped += 1;
                        continue;
                    }
                    None => break,
                },
            };
            /* Its header in front of it: nothing to say of a frame with its
             * checksums whole; one left to finish says where; a send carried
             * whole is to be cut by its segment size, its checksum partial. */
            let header = rx.header();
            self.rx_buf[start..start + HDR].copy_from_slice(&header.bytes());
            let total = hdr + len;
            let pair = self.steer(&self.rx_buf[HDR_MRG..HDR_MRG + len]);
            let mut span = VnetIoSpan::new(VnetIoStage::GuestRx, 0,
                u32::try_from(len).unwrap_or(u32::MAX), 1, pair, 0);
            if span.active() {
                span.set_id(netwire::trace_id(&self.rx_buf[HDR_MRG..HDR_MRG + len]));
            }
            let queue = rx_queue(pair);
            let mut segs = core::mem::take(&mut self.segs);
            let result = if merged {
                self.merge(mem, queue, total, start, &mut segs)
            } else {
                self.one_chain(mem, queue, total, start, &mut segs)
            };
            self.segs = segs;
            match result {
                Ok(Taken::In) => {
                    self.held = None;
                    self.rx_owed |= 1 << pair;
                    self.stats.received += 1;
                    if matches!(rx, Rx::Whole(_)) {
                        self.stats.whole += 1;
                    }
                }
                Ok(Taken::Wait) => {
                    /* Not buffers enough yet: the frame waits here, a kick
                     * asked for the driver's next -- and what it posted
                     * before the ask looked at now, the pass's bound
                     * bounding the looks. */
                    self.held = Some((len, rx));
                    match self.transport.live(queue).ok_or(Broken::Index).and_then(|q| q.ask_kick(mem)) {
                        Ok(true) => continue,
                        Ok(false) => break,
                        Err(e) => {
                            self.held = None;
                            self.broken = Some(e);
                            break;
                        }
                    }
                }
                Ok(Taken::Dropped) => {
                    self.held = None;
                    self.stats.dropped += 1;
                }
                Err(e) => {
                    self.held = None;
                    self.broken = Some(e);
                    break;
                }
            }
        }
        self.rx_interrupt(mem, now)
    }

    /// The pair a frame for the guest goes to: the one the guest last sent
    /// its flow from, if it still uses that one -- else the one the flow's
    /// hash picks among those it uses; the first for what is no flow, and
    /// for a pair whose receive queue the driver has not set up.
    fn steer(&self, frame: &[u8]) -> u16 {
        if self.active <= 1 {
            return 0;
        }
        let Some(hash) = flow(frame) else { return 0 };
        let learned = u16::from(self.flows[hash as usize % FLOWS]);
        let pair = if learned != 0 && learned <= self.active { learned - 1 } else { (hash % u32::from(self.active)) as u16 };
        if self.transport.ready(rx_queue(pair)) { pair } else { 0 }
    }

    /// The `total` bytes at `rx_buf[start..]`, header and frame, spread over
    /// as many of the driver's mergeable buffers as they take -- the count
    /// put in the header first -- or waiting for more, or dropped when as
    /// many as a frame may take would not hold it.
    fn merge(&mut self, mem: &GuestMemory, queue: u16, total: usize, start: usize, segs: &mut Vec<Seg>)
        -> core::result::Result<Taken, Broken>
    {
        let q = self.transport.live(queue).ok_or(Broken::Index)?;
        let (chains, taken) = match q.room_ahead(mem, total as u64, MAX_MERGE, segs, &mut self.single)? {
            Room::Taken(n) => (n, true),
            Room::Enough(n) => (n, false),
            Room::Wait => return Ok(Taken::Wait),
            Room::Never => return Ok(Taken::Dropped),
        };
        self.rx_buf[start + HDR..start + HDR_MRG].copy_from_slice(&chains.to_le_bytes());
        let mut used = [(0u16, 0u32); MAX_MERGE as usize];
        let entries = &mut used[..usize::from(chains)];
        let mut done = 0usize;
        for (i, slot) in entries.iter_mut().enumerate() {
            let (head, buffers) = if taken {
                let (head, seg) = &self.single[i];
                (*head, core::slice::from_ref(seg))
            } else {
                // If the driver changed its chains after room_ahead, never
                // publish a prefix whose header promises more.
                let head = q.pop(mem, segs)?.ok_or(Broken::Index)?;
                (head, segs.as_slice())
            };
            let written = write_chain(mem, buffers, &self.rx_buf[start + done..start + total]);
            done += written;
            *slot = (head, written as u32);
        }
        if done != total {
            for (_, len) in entries.iter_mut() {
                *len = 0;
            }
        }
        q.push_batch(mem, entries)?;
        Ok(if done == total { Taken::In } else { Taken::Dropped })
    }

    /// The `total` bytes at `rx_buf[start..]` into one chain of the
    /// driver's: waiting for one, or -- too short for them -- the frame
    /// dropped and the chain given back empty.
    fn one_chain(&mut self, mem: &GuestMemory, queue: u16, total: usize, start: usize, segs: &mut Vec<Seg>)
        -> core::result::Result<Taken, Broken>
    {
        let q = self.transport.live(queue).ok_or(Broken::Index)?;
        let Some(head) = q.pop(mem, segs)? else { return Ok(Taken::Wait) };
        let room: u64 = segs.iter().filter(|s| s.write).map(|s| u64::from(s.len)).sum();
        let written = if room < total as u64 { 0 } else { write_chain(mem, segs, &self.rx_buf[start..start + total]) };
        self.transport.live(queue).ok_or(Broken::Index)?.push(mem, head, written as u32)?;
        Ok(if written == total { Taken::In } else { Taken::Dropped })
    }

    /// The backend told what the driver comes to take, or stops taking.
    fn tell(&mut self, takes: Takes) {
        if self.told != takes {
            self.told = takes;
            self.backend.takes(takes);
        }
    }

    /// The receive interrupts owed for what was delivered, a pair's queue
    /// each, if their time is up at `now` -- and the next not before
    /// `rx_quiet_ns` from now, frames for the guest until then waking nobody
    /// (`Backend::quiet_until`): the device's round comes for them by then
    /// (`rx_due`). One the driver has said it does not want -- it is taking
    /// them already -- is not owed.
    fn rx_interrupt(&mut self, mem: &GuestMemory, now: u64) -> Raise {
        if self.rx_owed == 0 || now < self.rx_quiet_until {
            return Raise::default();
        }
        let owed = core::mem::take(&mut self.rx_owed);
        let mut raised = Raise::default();
        let mut wanted = false;
        for pair in 0..self.pairs {
            let queue = rx_queue(pair);
            if owed & (1 << pair) == 0 || !self.transport.live(queue).map_or(false, |q| q.wants_interrupt(mem)) {
                continue;
            }
            wanted = true;
            self.stats.rx_interrupts += 1;
            raised = raised.or(self.transport.interrupt(queue));
        }
        if wanted && self.rx_quiet_ns != 0 {
            self.rx_quiet_until = now.saturating_add(self.rx_quiet_ns);
            self.backend.quiet_until(self.rx_quiet_until);
        }
        raised
    }

    /// The driver's commands on the control queue, each answered in its
    /// writable byte: how many pairs it uses, within those offered, OK --
    /// anything else, none of it offered, an error. A change in the pairs
    /// it uses has what waits for the guest delivered at once, steered
    /// anew: a frame held for a pair it no longer uses waited on a notify
    /// from that pair's ring, which will never come -- and every frame
    /// behind it with it (hv-fuzz's `virtq` found it).
    fn control(&mut self, mem: &GuestMemory, now: u64) -> Raise {
        let Some(queue) = self.ctrl_queue() else { return Raise::default() };
        if self.broken.is_some() {
            return Raise::default();
        }
        let before = self.active;
        let mut answered = false;
        for _ in 0..PASS {
            let mut segs = core::mem::take(&mut self.segs);
            let Some(q) = self.transport.live(queue) else {
                /* Not set up: no command to take, and nothing to ask. */
                self.segs = segs;
                break;
            };
            let popped = q.pop(mem, &mut segs);
            let result = match popped {
                Ok(Some(head)) => {
                    let ack = self.command(mem, &segs);
                    let written = write_chain(mem, &segs, &[ack]);
                    self.transport.live(queue).ok_or(Broken::Index).and_then(|q| q.push(mem, head, written as u32))
                }
                Ok(None) => {
                    self.segs = segs;
                    match self.transport.live(queue).ok_or(Broken::Index).and_then(|q| q.ask_kick(mem)) {
                        Ok(true) => continue,
                        Ok(false) => break,
                        Err(e) => {
                            self.broken = Some(e);
                            break;
                        }
                    }
                }
                Err(e) => Err(e),
            };
            self.segs = segs;
            match result {
                Ok(()) => answered = true,
                Err(e) => {
                    self.broken = Some(e);
                    break;
                }
            }
        }
        let wants = answered && self.transport.live(queue).map_or(false, |q| q.wants_interrupt(mem));
        let raised = if wants { self.transport.interrupt(queue) } else { Raise::default() };
        if self.active == before {
            return raised;
        }
        raised.or(self.deliver(mem, now))
    }

    /// One command, read from the chain's readable buffers: its answer.
    fn command(&mut self, mem: &GuestMemory, segs: &[Seg]) -> u8 {
        self.stats.commands += 1;
        let mut c = [0u8; CTRL_HEADER + 2];
        let whole = read_chain(mem, segs, &mut c) == c.len();
        let mq = self.transport.driver_features() & F_MQ != 0;
        if whole && mq && c[0] == CTRL_MQ && c[1] == CTRL_MQ_VQ_PAIRS_SET {
            let pairs = u16::from_le_bytes([c[2], c[3]]);
            if (1..=self.pairs).contains(&pairs) {
                self.active = pairs;
                return CTRL_OK;
            }
        }
        self.stats.refused += 1;
        CTRL_ERR
    }
}

/// The features of `pairs` queue pairs: past one, a control queue and
/// multiqueue.
fn multiqueue(pairs: u16) -> u32 {
    if pairs > 1 { F_CTRL_VQ | F_MQ } else { 0 }
}

/// A frame's flow, the same both ways: for TCP and UDP over IPv4 or IPv6, a
/// hash of its protocol and its two ends -- address and port -- the lesser
/// first, so that what the guest sends and what comes back for it meet;
/// over IP with no ports to read -- another protocol, a fragment past the
/// first -- of the addresses alone; None for what is not IP.
fn flow(frame: &[u8]) -> Option<u32> {
    const ETH_HEADER: usize = 14;
    const ETHERTYPE_IPV4: u16 = 0x0800;
    const ETHERTYPE_IPV6: u16 = 0x86DD;
    const IPV4_HEADER: usize = 20;
    const IPV4_FRAGMENT_OFFSET: u16 = 0x1FFF;
    const IPV6_HEADER: usize = 40;
    const TCP: u8 = 6;
    const UDP: u8 = 17;
    let ethertype = u16::from_be_bytes([*frame.get(12)?, *frame.get(13)?]);
    let ip = frame.get(ETH_HEADER..)?;
    let (proto, a, b, l4) = match ethertype {
        ETHERTYPE_IPV4 => {
            let ihl = usize::from(*ip.first()? & 0x0F) * 4;
            if ihl < IPV4_HEADER {
                return None;
            }
            let fragment = u16::from_be_bytes([*ip.get(6)?, *ip.get(7)?]) & IPV4_FRAGMENT_OFFSET;
            let l4 = if fragment == 0 { ip.get(ihl..) } else { None };
            (*ip.get(9)?, ip.get(12..16)?, ip.get(16..20)?, l4)
        }
        ETHERTYPE_IPV6 => (*ip.get(6)?, ip.get(8..24)?, ip.get(24..IPV6_HEADER)?, ip.get(IPV6_HEADER..)),
        _ => return None,
    };
    let ports = match (proto, l4) {
        (TCP | UDP, Some(l4)) => (u16::from_be_bytes([*l4.first()?, *l4.get(1)?]),
                                  u16::from_be_bytes([*l4.get(2)?, *l4.get(3)?])),
        _ => (0, 0),
    };
    let (lo, hi) = if (a, ports.0) <= (b, ports.1) { ((a, ports.0), (b, ports.1)) } else { ((b, ports.1), (a, ports.0)) };
    /* FNV-1a. */
    let mut hash: u32 = 0x811C_9DC5;
    for bytes in [&[proto][..], lo.0, &lo.1.to_be_bytes(), hi.0, &hi.1.to_be_bytes()] {
        for &byte in bytes {
            hash = (hash ^ u32::from(byte)).wrapping_mul(0x0100_0193);
        }
    }
    Some(hash)
}

/// What a transmit pass has moved, chain by chain: the frames it made and
/// the bytes it copied out of the guest's memory (`TX_PASS_FRAMES`).
#[derive(Clone, Copy, Default)]
struct Moved {
    frames: usize,
    bytes: usize,
}

impl Moved {
    fn and(self, other: Moved) -> Moved {
        Moved { frames: self.frames.saturating_add(other.frames), bytes: self.bytes.saturating_add(other.bytes) }
    }
}

/// What became of a frame offered to the driver's buffers.
enum Taken {
    In,
    Wait,
    Dropped,
}

/// The chain's readable buffers, from the first, into `buf`: how many bytes
/// were read -- short of `buf` when they hold fewer, or one is not in
/// memory.
fn read_chain(mem: &GuestMemory, segs: &[Seg], buf: &mut [u8]) -> usize {
    let mut done = 0usize;
    for s in segs.iter().filter(|s| !s.write) {
        if done == buf.len() {
            break;
        }
        let n = (buf.len() - done).min(s.len as usize);
        let Some(at) = s.at(0) else { continue };
        if mem.read(at, &mut buf[done..done + n]).is_err() {
            break;
        }
        done += n;
    }
    done
}

/// `data` into the chain's writable buffers, one copy a buffer -- `GuestMemory`
/// taking it a page at a time -- as much as they hold: what was written. It
/// went a byte at a time once, through a 256-byte bounce buffer whose every
/// piece was mapped on its own -- host work on the vCPU's own CPU, for every
/// frame, while the guest waited.
fn write_chain(mem: &GuestMemory, segs: &[Seg], data: &[u8]) -> usize {
    let mut done = 0usize;
    for s in segs.iter().filter(|s| s.write) {
        if done == data.len() {
            break;
        }
        let n = (data.len() - done).min(s.len as usize);
        let Some(at) = s.at(0) else { continue };
        if mem.write(at, &data[done..done + n]).is_err() {
            break;
        }
        done += n;
    }
    done
}
