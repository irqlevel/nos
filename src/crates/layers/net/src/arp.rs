//! ARP: the cache that says which Ethernet address an IP address is at, and
//! the requests and replies that fill it.
//!
//! What the cache learns is RFC 826's merge: an ARP packet updates the entry
//! its sender has, and makes one only when it was addressed to this machine
//! -- so the requests every host on a busy link broadcasts for every other do
//! not fill the cache and push out the hosts the machine is talking to. It
//! learns only from ARP that is Ethernet and IPv4 through and through, from a
//! sender that is a host: a unicast MAC not this machine's own, an address a
//! host may have. A probe's sender, which has no address yet (RFC 5227), is
//! answered and not learnt; one that says it has this machine's address is
//! a conflict, and said so.
//!
//! Entries expire, so a host that changes its MAC is resolved again rather
//! than talked to at an address that has moved. A resolution that is not
//! cached sends a request and waits for the receive path to answer it,
//! retransmitting once a second so that one dropped broadcast does not cost
//! the whole timeout. A sender that cannot wait -- NAT, which forwards from
//! the receive path -- asks with `lookup_or_ask` instead: the cache's answer,
//! even one past its time, and a request sent to make it good again.

use core::sync::atomic::{AtomicU64, Ordering};

use crate::frame::Frame;
use crate::nic::Nic;
use kcore::sync::SpinLock;
use kcore::time;
use kcore::klog;

use crate::wire::{self, arp, eth, Mac, ARP_LEN, ETH_HDR_LEN, ETH_TYPE_ARP, ETH_TYPE_IP,
                  ARP_OP_REPLY, ARP_OP_REQUEST, MAC_BROADCAST};

const CACHE_SIZE: usize = 16;

/// How long an entry is good for. A host that changes its MAC is resolved
/// again after this.
const TTL_MS: u64 = 300_000;

/// A resolution sends this many requests, a second apart.
const RESOLVE_TRIES: u32 = 3;
const TRY_MS: u64 = 1000;

/// What `lookup_or_ask` sends goes out at most this often, whatever is
/// behind it: a guest that floods an address nothing answers for is not a
/// flood of broadcasts.
const ASK_GAP_MS: u64 = 100;
/// An entry this close to its end is asked for again by `lookup_or_ask`
/// while it is still used, so that a flow through it never meets the gap
/// between the entry expiring and the answer coming back.
const REFRESH_MS: u64 = 30_000;

/// An address conflict is said at most this often: a host that keeps
/// claiming this machine's address is not a flood of lines.
const CONFLICT_GAP_MS: u64 = 1000;

/// ARP's hardware type for Ethernet.
const HW_ETHERNET: u16 = 1;
const MAC_LEN: u8 = 6;
const IPV4_LEN: u8 = 4;

#[derive(Clone, Copy)]
struct Entry {
    device: usize,
    ip: u32,
    mac: Mac,
    made_ms: u64,
    revision: u64,
}

impl Entry {
    fn matches(&self, nic: &Nic, ip: u32) -> bool {
        self.revision != 0 && self.device == nic.slot() && self.ip == ip
    }
}

pub struct ArpTable {
    /// Lets TCP keep a next hop without taking the cache lock per packet.
    revision: AtomicU64,
    cache: SpinLock<[Entry; CACHE_SIZE]>,
    /// When `lookup_or_ask` last sent a request.
    asked_ms: AtomicU64,
    /// When a conflict was last said.
    conflict_ms: AtomicU64,
}

fn now_ms() -> u64 {
    time::boot_time().as_nanos() / kcore::consts::NS_PER_MS
}

impl ArpTable {
    pub fn new() -> Option<ArpTable> {
        Some(ArpTable {
            revision: AtomicU64::new(0),
            cache: SpinLock::new(
                [Entry { device: 0, ip: 0, mac: [0; 6], made_ms: 0, revision: 0 }; CACHE_SIZE])?,
            asked_ms: AtomicU64::new(0),
            conflict_ms: AtomicU64::new(0),
        })
    }

    pub(crate) fn revision(&self) -> u64 {
        self.revision.load(Ordering::Acquire)
    }

    /// The address of `ip`, if it is cached and has not expired. One that
    /// has is resolved again -- the answer puts it back in its place.
    pub fn lookup(&self, nic: &Nic, ip: u32) -> Option<Mac> {
        self.lookup_since(nic, ip, 0)
    }

    /// Ignore entries older than the address a SYN arrived from. A later
    /// change to an unrelated entry must not restore a stale next hop.
    pub(crate) fn lookup_since(&self, nic: &Nic, ip: u32, revision: u64) -> Option<Mac> {
        let cache = self.cache.lock();
        let now = now_ms();

        cache.iter()
            .find(|entry| entry.matches(nic, ip) && entry.revision > revision
                && now.saturating_sub(entry.made_ms) < TTL_MS)
            .map(|entry| entry.mac)
    }

    /// The address the cache has for `ip`, however old, and nothing asked:
    /// for a sender that can neither wait nor send a request -- a panic's
    /// report, which an entry five minutes old, the machine idle meanwhile,
    /// used to keep off the network altogether. The neighbour has seldom
    /// moved; sent to an address it left, the report is lost, as it was.
    pub fn known(&self, nic: &Nic, ip: u32) -> Option<Mac> {
        let cache = self.cache.lock();
        cache.iter().find(|entry| entry.matches(nic, ip)).map(|entry| entry.mac)
    }

    /// The address of `ip` from the cache, never waited for: for a sender
    /// that cannot sleep. An entry past its time is still used, as Linux
    /// uses a stale neighbour, while it is asked for again; a host that has
    /// moved is found at its new address one answer later. When it is not
    /// there at all, or is near or past its time, a request goes out -- one
    /// per `ASK_GAP_MS` at most -- and with none there the caller drops what
    /// it had to send, which its sender sends again.
    pub fn lookup_or_ask(&self, nic: &Nic, ip: u32) -> Option<Mac> {
        if !wire::host_address(ip, 0) {
            return None;
        }
        let now = now_ms();
        let (mac, ask) = {
            let cache = self.cache.lock();
            match cache.iter().find(|entry| entry.matches(nic, ip)) {
                Some(entry) => {
                    (Some(entry.mac), now.saturating_sub(entry.made_ms) >= TTL_MS - REFRESH_MS)
                }
                None => (None, true),
            }
        };

        /* The request goes out with no lock held */
        if ask {
            self.refresh(nic, ip);
        }
        mac
    }

    /// Ask again even before expiry when repeated retransmissions suggest
    /// the next hop may have moved. Share the limit with forwarding.
    pub(crate) fn refresh(&self, nic: &Nic, ip: u32) {
        if wire::host_address(ip, 0) && self.may_ask(now_ms()) {
            send(nic, ARP_OP_REQUEST, &MAC_BROADCAST, &[0; 6], ip);
        }
    }

    /// A request for `ip`, now: for a sender that knows what it will want
    /// before it wants it. It counts as `lookup_or_ask`'s last.
    pub fn ask(&self, nic: &Nic, ip: u32) {
        self.asked_ms.store(now_ms(), Ordering::Relaxed);
        send(nic, ARP_OP_REQUEST, &MAC_BROADCAST, &[0; 6], ip);
    }

    /// Whether a request may go out now, and if so the time taken: one
    /// caller of any two at once gets it.
    fn may_ask(&self, now: u64) -> bool {
        let last = self.asked_ms.load(Ordering::Relaxed);
        now.saturating_sub(last) >= ASK_GAP_MS
            && self.asked_ms.compare_exchange(last, now, Ordering::Relaxed, Ordering::Relaxed).is_ok()
    }

    /// What an ARP packet says of its sender: the entry it has is updated,
    /// and one is made only when `make`.
    fn learn(&self, nic: &Nic, ip: u32, mac: &Mac, make: bool) {
        let mut cache = self.cache.lock();
        let now = now_ms();

        /* The same IPv4 address on another link is a different neighbour.
         * Refresh this link's entry, else use a free slot or the oldest. */
        let slot = cache.iter().position(|entry| entry.matches(nic, ip)).or_else(|| {
            if !make {
                return None;
            }
            cache.iter().enumerate().min_by_key(|(_, entry)| entry.revision).map(|(i, _)| i)
        });
        if let Some(i) = slot {
            /* The cache lock serializes writers. Zero marks a free slot. */
            let revision = self.revision.load(Ordering::Relaxed).wrapping_add(1).max(1);
            cache[i] = Entry { device: nic.slot(), ip, mac: *mac, made_ms: now, revision };
            self.revision.store(revision, Ordering::Release);
        }
    }

    /// What the receive path hands over: a request for this machine's
    /// address is answered, and the sender learnt as the module's head says.
    pub fn process(&self, nic: &Nic, frame: &[u8]) {
        if frame.len() < ETH_HDR_LEN + ARP_LEN {
            return;
        }

        let packet = &frame[ETH_HDR_LEN..];
        if wire::be16(packet, arp::HW_TYPE) != HW_ETHERNET
            || wire::be16(packet, arp::PROTO_TYPE) != ETH_TYPE_IP
            || packet[arp::HW_SIZE] != MAC_LEN
            || packet[arp::PROTO_SIZE] != IPV4_LEN
        {
            return;
        }
        let opcode = arp::opcode(packet);
        if opcode != ARP_OP_REQUEST && opcode != ARP_OP_REPLY {
            return;
        }

        let sender_mac = arp::sender_mac(packet);
        let sender_ip = arp::sender_ip(packet);
        let own = nic.ip();
        /* A sender that is no host: a group, everyone, nobody -- or this
         * machine's own frame come back. */
        if sender_mac[0] & 1 != 0 || sender_mac == [0; 6] || sender_mac == nic.mac() {
            return;
        }
        if sender_ip != 0 && !wire::host_address(sender_ip, nic.mask()) {
            return;
        }
        if own != 0 && sender_ip == own {
            self.conflict(&sender_mac, own);
            return;
        }

        let target = arp::target_ip(packet);
        /* For this machine's address, or -- the outer device of NAT -- a
         * public address mapped one to one there, answered as that address */
        let for_us = own != 0 && target == own;
        let as_public = !for_us && target != 0 && crate::nat::answers_for(nic, target);
        if sender_ip != 0 {
            self.learn(nic, sender_ip, &sender_mac, for_us || as_public);
        }

        /* The reply goes out with no lock held */
        if opcode == ARP_OP_REQUEST {
            if for_us {
                send(nic, ARP_OP_REPLY, &sender_mac, &sender_mac, sender_ip);
            } else if as_public {
                send_as(nic, target, ARP_OP_REPLY, &sender_mac, &sender_mac, sender_ip);
            }
        }
    }

    /// `ip` said to be at `nic`'s MAC to everyone on its link, unasked: a
    /// gratuitous request (RFC 5227's announcement), sender and target both
    /// `ip` -- what a public address mapped there is announced with, so
    /// that a router that had it elsewhere hears of it now.
    pub fn announce(&self, nic: &Nic, ip: u32) {
        send_as(nic, ip, ARP_OP_REQUEST, &MAC_BROADCAST, &[0; 6], ip);
    }

    /// Another host says it has this machine's address: said, at most once
    /// a second.
    fn conflict(&self, mac: &Mac, own: u32) {
        let now = now_ms();
        let last = self.conflict_ms.load(Ordering::Relaxed);
        if now.saturating_sub(last) >= CONFLICT_GAP_MS
            && self.conflict_ms.compare_exchange(last, now, Ordering::Relaxed, Ordering::Relaxed).is_ok()
        {
            klog!(0, "arp: {} says it has this machine's address {}", wire::MacHex(*mac), wire::Ipv4(own));
        }
    }

    /// The address of `ip`: from the cache, or by asking for it. None when
    /// nothing answers.
    pub fn resolve(&self, nic: &Nic, ip: u32) -> Option<Mac> {
        /* Nothing a host may not be is asked for: nobody could answer. */
        if !wire::host_address(ip, 0) {
            return None;
        }
        if let Some(mac) = self.lookup(nic, ip) {
            return Some(mac);
        }

        for _ in 0..RESOLVE_TRIES {
            send(nic, ARP_OP_REQUEST, &MAC_BROADCAST, &[0; 6], ip);

            /* The receive softirq is what fills the cache, so this has to
             * sleep rather than spin: a poll that never yields would keep
             * the answer from ever arriving. And a second by the clock, not
             * a thousand sleeps of a millisecond: a sleep ends at its CPU's
             * next scheduling point, which on an idle CPU is the tick, ten
             * milliseconds on -- a thousand of them were ten seconds a try,
             * half a minute for a host that is not there. */
            let deadline = now_ms() + TRY_MS;
            loop {
                if let Some(mac) = self.lookup(nic, ip) {
                    return Some(mac);
                }
                if now_ms() >= deadline {
                    break;
                }
                kcore::task::sleep_ms(1);
            }
        }

        None
    }

    /// The Ethernet address a datagram to `dst` goes to out of `nic`: a
    /// broadcast's or a group's own, or -- asked of ARP, through the gateway
    /// for an address off the subnet -- the host's. None when nothing
    /// answers, and then nothing is sent: handed to the link's broadcast
    /// address instead, it would reach every host there but the one it was
    /// for (RFC 1122 3.3.6), and no router forwards it. Task context: ARP
    /// sleeps while it waits.
    pub fn destination(&self, nic: &Nic, dst: u32) -> Option<Mac> {
        match link_mac(nic, dst) {
            Some(mac) => Some(mac),
            None => self.resolve(nic, nic.route_ip(dst)),
        }
    }

    /// The cache, into `out`, one entry per (ip, mac) pair: how many there
    /// are, and what each one is.
    pub fn snapshot(&self, out: &mut [(u32, Mac)]) -> usize {
        let cache = self.cache.lock();

        let mut at = 0;
        for entry in cache.iter() {
            if entry.revision != 0 && at < out.len() {
                out[at] = (entry.ip, entry.mac);
                at += 1;
            }
        }
        at
    }
}

/// The Ethernet address a datagram to `dst` goes to without asking ARP: the
/// link's broadcast for the limited broadcast and for the broadcast of the
/// device's subnet, and a group's own address for a multicast (RFC 1112
/// 6.4). None for a unicast address, which is ARP's to answer.
pub fn link_mac(nic: &Nic, dst: u32) -> Option<Mac> {
    const MULTICAST_PREFIX: [u8; 3] = [0x01, 0x00, 0x5E];
    const GROUP_BITS: u32 = 0x007F_FFFF;

    if dst == u32::MAX || nic.subnet_broadcast(dst) {
        return Some(MAC_BROADCAST);
    }
    if dst >> 28 == 0xE {
        let group = (dst & GROUP_BITS).to_be_bytes();
        return Some([MULTICAST_PREFIX[0], MULTICAST_PREFIX[1], MULTICAST_PREFIX[2], group[1], group[2],
                     group[3]]);
    }
    None
}

/// One ARP packet out of the device: a request broadcast, or a reply to the
/// host that asked.
fn send(nic: &Nic, opcode: u16, eth_dst: &Mac, target_mac: &Mac, target_ip: u32) {
    send_as(nic, nic.ip(), opcode, eth_dst, target_mac, target_ip);
}

/// One ARP packet out of the device as `sender_ip` -- the device's own, or
/// a public address NAT maps there.
fn send_as(nic: &Nic, sender_ip: u32, opcode: u16, eth_dst: &Mac, target_mac: &Mac, target_ip: u32) {
    let len = ETH_HDR_LEN + ARP_LEN;
    let mut frame = match Frame::alloc_tx(len) {
        Some(frame) => frame,
        None => {
            klog!(0, "arp: no frame to send with");
            return;
        }
    };

    frame.set_len(len);
    let mac = nic.mac();
    {
        let buf = frame.data_mut();
        buf[..len].fill(0);
        eth::write(buf, eth_dst, &mac, ETH_TYPE_ARP);
        arp::write(&mut buf[ETH_HDR_LEN..], opcode, &mac, sender_ip, target_mac, target_ip);
    }

    if !nic.transmit(frame) {
        klog!(0, "arp: the frame could not be queued");
    }
}

/* Keeps the wire module in use for the accessors above */
pub use wire::ARP_LEN as PACKET_LEN;
