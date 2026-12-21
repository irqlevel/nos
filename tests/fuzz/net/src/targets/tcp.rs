//! `tcp`: connections between the machine's programs and a peer on the
//! wire -- opened either way, data both ways, closed or aborted either way
//! -- over a link that loses, repeats, delays and reorders what it carries,
//! and loses some of what the machine sends too, so that its sender finds a
//! loss by duplicate acknowledgements and by its timer and sends again what
//! went missing; with an attacker putting segments of its own into them,
//! ICMP errors quoting them, and time passing through every timer the
//! machine has. One port's listener is a bulk one (`Buffers::Bulk`): what it
//! accepts has its buffers grown as it is taken, what had arrived moved
//! across, and scales its window when the peer's SYN offers to. Another's
//! is a growable one (`Buffers::Growable`), as sshd's is: it scales its
//! window the same and starts on the slot's own buffers, and a program grows
//! any of its connections at any moment (`Tcp::grow`) -- a send waiting on
//! it, data in flight, some of it SACKed, some lost -- every byte buffered
//! and in flight moved across, and none of either stream lost or doubled.
//!
//! Some connections are links of the kind ipcnet's are, given a floor
//! of their own for their retransmission timeout (`set_rto_floor`) --
//! mostly the 20 ms a link to another nos is given, under the timer's 200
//! ms sweep, so a retransmission the timer is not woken for is late by
//! most of a sweep and seen (`check_tcp_timer`).
//!
//! What the machine's programs are handed by `recv` must be the peer's
//! stream, byte for byte and in order, and end only where the peer ended
//! it; what the peer is handed must be the programs'. Segments the attacker
//! puts in from outside every window must change nothing. And once every
//! program has closed what it had and the timers have run out, the machine
//! must hold nothing: no slot, no frame, no task still waiting.

use std::collections::BTreeMap;

use net::tcp::{Buffers, Conn, Receive, ALLOW_MAX, LINK_MIN_RTO_MS, LISTEN_BACKLOG, MIN_RTO_MS, RST_BURST,
               RST_INTERVAL_US, TCP};
use netwire::{icmp, tcp as seg, IP_PROTO_ICMP, IP_PROTO_TCP};

use crate::input::noise;
use crate::machine::{sched, ETH0_MAC};
use crate::world::frames::{self, Ip, Sum};
use crate::world::lan::Lan;
use crate::world::tcpm::{self, S, Tcp};
use crate::world::{App, Link, Net, Peers, World, ETH0_IP, GW_IP, GW_MAC, MASK};
use crate::Input;

const MS: u64 = 1_000_000;
const SEC: u64 = 1_000_000_000;

/// The peer: on the machine's LAN, or beyond the gateway.
const NEAR_IP: u32 = 0x0A00_0264;
const NEAR_MAC: [u8; 6] = [0x02, 0x00, 0x00, 0x00, 0x00, 0x64];
const FAR_IP: u32 = 0x5DB8_D822;

/// The ports the machine listens on -- one of them a bulk listener's, one
/// a listener's with an allowlist -- and where the peer's own listening
/// ports -- one for each connect of the machine's -- begin.
const LISTEN_PORTS: [u16; 6] = [7001, 7002, 22, BULK_PORT, ALLOW_PORT, GROW_PORT];
const BULK_PORT: u16 = 7003;
/// The growable listener (`Buffers::Growable`): sshd's kind.
const GROW_PORT: u16 = 7006;
/// The listener with an allowlist (`listen_allowed`): which addresses it
/// answers is the input's, and changes as the input says.
const ALLOW_PORT: u16 = 7004;
/// A host on the LAN no program of the machine talks to: it sends the
/// listeners segments of every kind, and floods a port nobody listens on.
const STRANGER_IP: u32 = 0x0A00_02C8;
const STRANGER_MAC: [u8; 6] = [0x02, 0x00, 0x00, 0x00, 0x00, 0xC8];
const STRANGER_PORT_BASE: u16 = 50000;
/// A port nobody listens on
const CLOSED_PORT: u16 = 9;
/// The churn's listener (`State::churn`), and the stranger's ports for it:
/// past the flood's and the stranger's own.
const CHURN_PORT: u16 = 7005;
/* The churn's listener is its own: one of the input's listeners' ports
   would have its accepts take the peer's connections there and close them */
const _: () = {
    let mut i = 0;
    while i < LISTEN_PORTS.len() {
        assert!(LISTEN_PORTS[i] != CHURN_PORT, "a listener on the churn's port");
        i += 1;
    }
};
const CHURN_PORT_BASE: u16 = 53000;
const PEER_PORT_BASE: u16 = 8000;
const PEER_SRC_BASE: u16 = 30000;

/// A second device, eth1, standing for the hypervisor's switch (`hv0`):
/// the machine's address on it, and a guest behind it and its ports.
const ETH1_MAC: [u8; 6] = [0x02, 0x00, 0x00, 0x00, 0x64, 0x01];
const ETH1_IP: u32 = 0x0A00_6401;
const GUEST_IP: u32 = 0x0A00_6402;
const GUEST_MAC: [u8; 6] = [0x02, 0x00, 0x00, 0x00, 0x64, 0x02];
const GUEST_PORT_BASE: u16 = 40000;

/// What the peer and the LAN do with what the machine sends.
struct Wire {
    lan: Lan,
    tcp: Tcp,
    /// Segments that are not the peer's: for the attacker's quotes.
    seen: Vec<Vec<u8>>,
    /// Of what the machine sends with data in it, how much in 256 the link
    /// loses on its way to the peer, and the stream of choices that says
    /// which (xorshift, from the input).
    machine_loss: u32,
    choices: u64,
    /// The allowlisted listener's list as the model has it: None for
    /// anyone -- no list, or no listener -- and the addresses any list of
    /// the input has admitted. Nothing may leave its port for any other.
    allow: Option<Vec<(u32, u8)>>,
    admitted: Vec<u32>,
}

impl Wire {
    /// The allowlisted listener's list from now on: `allow`, None for
    /// anyone. What it admits of the hosts that send to it is admitted for
    /// the rest of the input -- a connection made stays when its address
    /// leaves the list.
    fn allow_now(&mut self, allow: Option<Vec<(u32, u8)>>, peer_ip: u32) {
        for ip in [peer_ip, STRANGER_IP] {
            if admits(&allow, ip) && !self.admitted.contains(&ip) {
                self.admitted.push(ip);
            }
        }
        self.allow = allow;
    }

    /// Whether the link loses a segment of the machine's carrying `data`:
    /// one with data in it, at `machine_loss` in 256. Its pure
    /// acknowledgements, its SYNs and its FINs all arrive.
    fn loses(&mut self, data: usize) -> bool {
        if self.machine_loss == 0 || data == 0 {
            return false;
        }
        self.choices ^= self.choices << 13;
        self.choices ^= self.choices >> 7;
        self.choices ^= self.choices << 17;
        (self.choices % 256) < u64::from(self.machine_loss)
    }
}

impl Peers for Wire {
    fn on_frame(&mut self, net: &mut Net, frame: &[u8]) {
        if self.lan.on_frame(net, frame) {
            return;
        }
        if let Some(p) = crate::world::check::ipv4_parts(frame) {
            if p.proto == IP_PROTO_TCP && p.l4.len() >= seg::HDR_LEN && seg::src_port(p.l4) == ALLOW_PORT {
                invariant!(self.admitted.contains(&p.dst), "the machine sent flags {:#04x} from port {}, which \
                           answers its allowlist alone, to {}, which no list of this input admitted",
                           seg::flags(p.l4), ALLOW_PORT, netwire::Ipv4(p.dst));
            }
            /* The stranger keeps nothing: not the peer's, nor a quote */
            if p.dst == STRANGER_IP {
                return;
            }
            if p.proto == IP_PROTO_TCP && self.loses(tcp_payload_len(frame)) {
                crate::common::runner::reached("tcp: the link lost a segment of the machine's");
                return;
            }
            if p.proto == IP_PROTO_TCP && self.seen.len() < 256 {
                self.seen.push(frame.to_vec());
            }
        }
        self.tcp.on_frame(net, frame);
    }

    fn next_timer(&self) -> u64 {
        self.tcp.next_timer()
    }

    fn on_timer(&mut self, net: &mut Net) {
        self.tcp.on_timer(net);
    }
}

/// What a program on the machine is doing with a connection.
enum Call {
    Connect(App<Option<usize>>),
    Accept(App<Option<usize>>),
    Send(App<isize>, u64),
    /// A receive, and its timeout -- 0 for none.
    Recv(App<(isize, Vec<u8>)>, u64),
}

/// A connection, as the target knows it: the machine's end, the peer's,
/// and what the machine's program has sent and read.
struct Link2 {
    id: usize,
    /// The machine's end, once its program has it.
    conn: Option<&'static Conn>,
    /// The peer's port.
    port: u16,
    sent: u64,
    got: u64,
    eof: bool,
    /// The program has closed or aborted it: never touched again.
    done: bool,
    aborted: bool,
    /// Something outside the two ends could have ended it: the peer went
    /// quiet, an ICMP error named it, the link lost a lot.
    fragile: bool,
    call: Option<Call>,
    /// The floor its program gives its timeout once it has the
    /// connection, if it gives one -- what it asks, taken or refused.
    floor: Option<u64>,
    /// The connection's generation once the program has it, what a wake is
    /// held to; the wakes of it so far -- what alone may end a receive with
    /// no timeout as a timeout does -- and how many there had been as the
    /// receive before the one under way was asked for. The kernel's
    /// receive takes a wake at its next look: one before the receive
    /// before began was that one's, with data or without, and so a receive
    /// that comes back woken had a wake since the one before it began --
    /// however late the model sees either come back.
    generation: u64,
    wakes: u64,
    wakes_then: [u64; 2],
}

struct State {
    w: World<Wire>,
    links: Vec<Link2>,
    /// The machine's listeners, and the accepts waiting on them.
    listeners: Vec<(u16, Option<&'static Conn>)>,
    accepts: Vec<(usize, App<Option<usize>>)>,
    next_peer_port: u16,
    next_src_port: u16,
    nic: net::Nic,
    peer_ip: u32,
    /// Connections the machine accepted, by the peer's port: each once.
    accepted: BTreeMap<u16, usize>,
    lossy: bool,
    /// eth1, when the input registered it.
    guest: Option<net::Nic>,
    /// The stranger's next port for a churn (`churn`): each connection of
    /// every churn its own, since a SYN for the four addresses of one still
    /// in TIME-WAIT is that one's, as it should be.
    churn_port: u16,
}

/// The floor a program asks for its connection's timeout, if it asks:
/// mostly a link's 20 ms, now and then any other -- out of the range a
/// floor may be too.
fn floor(r: &mut Input) -> Option<u64> {
    match r.u8() % 4 {
        0 | 1 => None,
        2 => Some(LINK_MIN_RTO_MS),
        _ => Some(r.pick(&[LINK_MIN_RTO_MS, 30, 50, 100, MIN_RTO_MS, 0, 1, 19, 201, 8000, u64::MAX])),
    }
}

/// A connection's word, as the module ABI hands it out (`Tcp::word_of`):
/// its slot and the generation the slot holds now.
fn conn_word(c: &'static Conn) -> usize {
    TCP.word_of(c)
}

fn conn_of(word: usize) -> &'static Conn {
    TCP.by_word(word).expect("a connection the pool gave out, still the one its word was made for")
}

/// Whether the allowlist `allow` admits `ip`, as the model reads one -- None
/// for anyone.
fn admits(allow: &Option<Vec<(u32, u8)>>, ip: u32) -> bool {
    allow.as_ref().map_or(true, |nets| nets.iter().any(|&(net, prefix)| {
        let mask = if prefix == 0 { 0 } else { u32::MAX << (32 - u32::from(prefix.min(32))) };
        ip & mask == net & mask
    }))
}

/// An allowlist of the input's: nobody, everybody, the peer alone, the
/// stranger alone, the LAN's /24 -- the near peer's and the stranger's --
/// or as many hosts as a list holds and one more, or a prefix past 32: the
/// last two refused.
fn allow_list(r: &mut Input, peer_ip: u32) -> Vec<(u32, u8)> {
    match r.u8() % 9 {
        0 => Vec::new(),
        1 => vec![(r.u32(), 0)],
        2 => vec![(STRANGER_IP, 32)],
        3 => vec![(ETH0_IP & MASK, 24)],
        4 => {
            let n = r.pick(&[ALLOW_MAX - 1, ALLOW_MAX, ALLOW_MAX + 1]);
            let mut nets: Vec<(u32, u8)> = (0..n - 1).map(|i| (0xC0A8_0000 | i as u32, 32)).collect();
            nets.push((peer_ip, 32));
            nets
        }
        5 => vec![(peer_ip, r.pick(&[33u8, 255]))],
        _ => vec![(peer_ip, r.pick(&[32u8, 31, 8]))],
    }
}

/// The kernel's verdicts on the allowlisted listener `l` held to the
/// model's: for the peer, the stranger, the networks' own edges and an
/// address of the input's.
fn check_allow(l: &'static Conn, allow: &Option<Vec<(u32, u8)>>, peer_ip: u32, r: &mut Input) {
    let mut ips = vec![peer_ip, STRANGER_IP, r.u32(), ETH0_IP & MASK, (ETH0_IP & MASK) | 0xFF];
    if let Some(nets) = allow {
        for &(net, prefix) in nets.iter().take(4) {
            let host = if prefix >= 32 { 0 } else { u32::MAX >> prefix.min(31) };
            ips.extend([net, net | host, net.wrapping_sub(1), (net | host).wrapping_add(1)]);
        }
    }
    for ip in ips {
        let theirs = TCP.admits(l, ip);
        invariant!(theirs == Some(admits(allow, ip)), "the allowlisted listener answers {} {:?}, the model {}",
                   netwire::Ipv4(ip), theirs, admits(allow, ip));
    }
}

/// Whether the kernel takes `nets` as an allowlist.
fn allow_valid(nets: &[(u32, u8)]) -> bool {
    nets.len() <= ALLOW_MAX && nets.iter().all(|&(_, prefix)| prefix <= 32)
}

/// The resets in `frames` whose address and source port `keep` keeps.
fn resets(frames: &[Vec<u8>], keep: impl Fn(u32, u16) -> bool) -> u64 {
    frames.iter().filter(|f| {
        let Some(p) = crate::world::check::ipv4_parts(f) else { return false };
        p.proto == IP_PROTO_TCP && p.l4.len() >= seg::HDR_LEN && seg::flags(p.l4) & seg::RST != 0
            && keep(p.dst, seg::src_port(p.l4))
    }).count() as u64
}

impl State {
    fn ep(&self, l: &Link2) -> Option<usize> {
        self.w.peers.tcp.eps.iter().rposition(|e| e.id == l.id)
    }

    /// The machine's slot for link `k`, as `tcpstat` shows it.
    fn slot(&self, k: usize) -> Option<net::tcp::ConnInfo> {
        let port = self.links[k].port;
        (0..net::tcp::MAX_CONNECTIONS).filter_map(|i| TCP.snapshot(i))
            .find(|c| c.remote_port == port && c.remote_ip == self.peer_ip)
    }

    /* ---- what the machine's programs do ---- */

    fn connect(&mut self, r: &mut Input) {
        let id = self.links.len();
        let port = self.next_peer_port;
        self.next_peer_port += 1;
        /* The peer listens there, mostly; sometimes nobody does, and it
         * answers a reset; sometimes it is not there at all. */
        match r.u8() % 8 {
            0 => {}
            1 => self.w.peers.tcp.ignored.push(port),
            _ => self.w.peers.tcp.listening.push((port, id)),
        }
        self.w.peers.tcp.accept_iss = iss(r);
        self.w.peers.tcp.accept_mss = match r.u8() % 8 {
            0 => None,
            1 => Some(r.pick(&[0u16, 1, 88, 535, 65535])),
            _ => Some(r.pick(&[1460u16, 536, 1200])),
        };
        self.w.peers.tcp.accept_window = r.pick(&[8192u32, 65535, 1024, 100, 0, 3000, 1 << 20, 300_000]);
        /* A peer that scales, at a shift of every size -- past RFC 7323's
         * largest too -- or one that does not. */
        self.w.peers.tcp.accept_ws = match r.u8() % 4 {
            0 => None,
            1 => Some(r.pick(&[0u8, 1, 14, 15, 255])),
            _ => Some(r.pick(&[7u8, 2, 9])),
        };
        /* A peer that takes SACK, mostly, as every stack of today does --
         * saying as many blocks as fit, fewer, or none at all -- or one
         * that does not. */
        self.w.peers.tcp.accept_sack = r.u8() % 4 != 0;
        self.w.peers.tcp.sack_blocks = sack_blocks(r);
        self.w.peers.tcp.renege_every = renege_every(r);
        /* A connection of the slot's own buffer, or one that fetches in
         * bulk: its own buffer and the window scaled to it. */
        let receive = match r.u8() % 3 {
            0 => Receive::Small,
            1 => Receive::Bulk,
            _ => Receive::Both,
        };
        let nic = self.nic;
        let ip = self.peer_ip;
        let app = App::spawn("connect", r.below(4) as u32,
                             move || TCP.connect(&nic, ip, port, 0, receive).map(conn_word));
        let floor = floor(r);
        self.links.push(Link2 { id, conn: None, port, sent: 0, got: 0, eof: false, done: false, aborted: false,
                                fragile: self.lossy, call: Some(Call::Connect(app)), floor, generation: 0,
                                wakes: 0, wakes_then: [0; 2] });
    }

    fn peer_connect(&mut self, r: &mut Input) {
        let id = self.links.len();
        let port = self.next_src_port;
        self.next_src_port += 1;
        let mport = r.pick(&LISTEN_PORTS);
        let opts = match r.u8() % 8 {
            0 => Vec::new(),
            1 => {
                /* Options of every kind and length, well made or not. */
                let n = r.below(12) as usize;
                let mut o = r.bytes(n);
                o.extend_from_slice(&frames::mss(r.pick(&[0u16, 1, 1460, 65535])));
                o
            }
            /* A window scale offered: a bulk listener's connection scales */
            2 | 3 => {
                let mut o = frames::mss(r.pick(&[1460u16, 536, 1400, 100]));
                if r.u8() % 4 != 0 {
                    o.extend_from_slice(&frames::sack_perm());
                }
                o.extend_from_slice(&frames::ws(r.pick(&[0u8, 2, 7, 14, 15])));
                o
            }
            /* SACK offered, mostly, as stacks of today do */
            _ => {
                let mut o = frames::mss(r.pick(&[1460u16, 536, 1400, 100]));
                if r.u8() % 4 != 0 {
                    o.extend_from_slice(&frames::sack_perm());
                }
                o
            }
        };
        let window = r.pick(&[8192u32, 65535, 1024, 0, 600, 262_144, 1 << 20]);
        let s = iss(r);
        let e = self.w.peers.tcp.connect(&mut self.w.net, id, port, ETH0_IP, mport, s, opts, window);
        self.w.peers.tcp.eps[e].sack_blocks = sack_blocks(r);
        self.w.peers.tcp.eps[e].renege_every = renege_every(r);
        let floor = floor(r);
        self.links.push(Link2 { id, conn: None, port, sent: 0, got: 0, eof: false, done: false, aborted: false,
                                fragile: self.lossy, call: None, floor, generation: 0, wakes: 0, wakes_then: [0; 2] });
    }

    fn accept(&mut self, r: &mut Input) {
        if self.accepts.len() >= 4 {
            return;
        }
        let k = r.below(self.listeners.len() as u64) as usize;
        let Some(l) = self.listeners[k].1 else { return };
        let timeout = if r.u8() < 16 { 0 } else { r.pick(&[1u64, 50, 1000, 5000]) };
        let app = App::spawn("accept", r.below(4) as u32, move || TCP.accept(l, timeout).map(conn_word));
        self.accepts.push((k, app));
    }

    /// The link `k`'s machine end, when the program has it and is not
    /// busy with it.
    fn idle(&self, k: usize) -> Option<&'static Conn> {
        let l = &self.links[k];
        if l.done || l.call.is_some() {
            return None;
        }
        l.conn
    }

    fn send(&mut self, r: &mut Input, k: usize) {
        let Some(c) = self.idle(k) else { return };
        let n = match r.u8() % 8 {
            0 => r.below(20_000) as u64,
            1 => 0,
            _ => r.below(3000) as u64,
        };
        let timeout = if r.u8() < 16 { 0 } else { r.pick(&[1u64, 10, 200, 3000]) };
        let (id, from) = (self.links[k].id, self.links[k].sent);
        if let Some(e) = self.ep(&self.links[k]) {
            let ep = &mut self.w.peers.tcp.eps[e];
            ep.offered = ep.offered.max(from + n);
        }
        let app = App::spawn("send", r.below(4) as u32, move || {
            let data: Vec<u8> = (from..from + n).map(|o| tcpm::machine_byte(id, o)).collect();
            TCP.send(c, &data, timeout)
        });
        self.links[k].call = Some(Call::Send(app, n));
    }

    /// A program grows its connection's buffers to bulk ones, under way --
    /// a call of its perhaps waiting on it, data in flight, some of it
    /// SACKed or lost -- as sshd does a session's that starts to copy files.
    fn grow(&mut self, r: &mut Input, k: usize) {
        let l = &self.links[k];
        let Some(c) = l.conn.filter(|_| !l.done) else { return };
        let waiting = l.call.is_some();
        let app = App::spawn("grow", r.below(4) as u32, move || TCP.grow(c));
        invariant!(self.w.wait_app(&app, 10 * SEC), "a grow of connection {} never returned", k);
        if app.take() == Some(true) {
            crate::common::runner::reached("tcp: a connection grown under way");
            if waiting {
                crate::common::runner::reached("tcp: a connection grown with a call waiting on it");
            }
        }
    }

    fn recv(&mut self, r: &mut Input, k: usize) {
        let Some(c) = self.idle(k) else { return };
        let n = r.pick(&[1usize, 16, 1460, 8192, 20000]);
        let timeout = if r.u8() < 16 { 0 } else { r.pick(&[1u64, 10, 200, 3000]) };
        let l = &mut self.links[k];
        l.wakes_then = [l.wakes_then[1], l.wakes];
        let app = App::spawn("recv", r.below(4) as u32, move || {
            let mut buf = vec![0u8; n];
            let got = TCP.recv(c, &mut buf, timeout);
            buf.truncate(got.max(0) as usize);
            (got, buf)
        });
        self.links[k].call = Some(Call::Recv(app, timeout));
    }

    fn close(&mut self, k: usize, abort: bool) {
        let Some(c) = self.idle(k) else { return };
        let l = &mut self.links[k];
        l.done = true;
        l.aborted = abort;
        let (id, sent) = (l.id, l.sent);
        if let Some(e) = self.w.peers.tcp.eps.iter().rposition(|e| e.id == id) {
            self.w.peers.tcp.eps[e].closed_at = Some(sent);
        }
        if abort {
            TCP.abort(c);
        } else {
            TCP.close(c);
        }
    }

    /* ---- what comes back ---- */

    /// Every call that has returned, held to what it had to return.
    fn harvest(&mut self) {
        for k in 0..self.links.len() {
            let Some(call) = self.links[k].call.take() else { continue };
            match call {
                Call::Connect(app) => match app.take() {
                    None => self.links[k].call = Some(Call::Connect(app)),
                    Some(Some(word)) => {
                        /* The machine had a SYN-ACK: the peer's, which it
                         * sent when the SYN came -- or the attacker's. */
                        let e = self.ep(&self.links[k]);
                        let tainted = self.w.peers.tcp.eps.iter().any(|e| e.tainted);
                        invariant!(tainted || e.is_some(), "connection {} connected to a port nobody answered on", k);
                        self.links[k].conn = Some(conn_of(word));
                        self.links[k].generation = TCP.generation(conn_of(word));
                        self.give_floor(k, true);
                    }
                    Some(None) => self.links[k].done = true,
                },
                Call::Accept(_) => {}
                Call::Send(app, asked) => match app.take() {
                    None => self.links[k].call = Some(Call::Send(app, asked)),
                    Some(n) => {
                        invariant!(n >= -1 && n <= asked as isize, "a send of {} bytes answered {}", asked, n);
                        if n > 0 {
                            self.links[k].sent += n as u64;
                        }
                    }
                },
                Call::Recv(app, timeout) => match app.take() {
                    None => self.links[k].call = Some(Call::Recv(app, timeout)),
                    Some((n, data)) => {
                        /* A receive with no timeout comes back as one only
                         * when its connection was woken -- by its own
                         * generation, no other's */
                        let l = &self.links[k];
                        let woken = l.wakes > l.wakes_then[0];
                        invariant!(n != net::tcp::RECV_TIMEOUT || timeout != 0 || woken,
                                   "connection {}'s receive with no timeout came back as a timeout, never woken", k);
                        self.received(k, n, &data)
                    }
                },
            }
        }
        let mut still = Vec::new();
        for (lk, app) in std::mem::take(&mut self.accepts) {
            match app.take() {
                None => still.push((lk, app)),
                Some(None) => {}
                Some(Some(word)) => self.accepted_one(conn_of(word)),
            }
        }
        self.accepts = still;
    }

    fn accepted_one(&mut self, c: &'static Conn) {
        let (ip, port) = TCP.peer(c);
        invariant!(ip == self.peer_ip, "accepted a connection from {}, not the peer", netwire::Ipv4(ip));
        let k = self.links.iter().position(|l| l.port == port && l.conn.is_none());
        let Some(k) = k else {
            panic!("invariant: accepted a connection from port {} the peer never opened, or twice", port);
        };
        invariant!(self.accepted.insert(port, k).is_none(), "the connection from port {} accepted twice", port);
        let e = self.ep(&self.links[k]);
        let ok = e.is_some_and(|e| {
            let ep = &self.w.peers.tcp.eps[e];
            ep.tainted || ep.st != S::SynSent || ep.reset.is_some()
        });
        invariant!(ok, "accepted connection {} before the peer had the machine's SYN-ACK", k);
        self.links[k].conn = Some(c);
        self.links[k].generation = TCP.generation(c);
        self.give_floor(k, true);
    }

    /// A wake of link `k`'s connection: by its generation, mostly, or by one
    /// it never had -- and, for a link closed, by its last, which the slot
    /// handed out again since must never feel.
    fn wake(&mut self, r: &mut Input, k: usize) {
        let l = &self.links[k];
        let Some(c) = l.conn else { return };
        let own = !l.done && r.u8() >= 32;
        let generation = if own || l.done { l.generation } else { l.generation.wrapping_add(1 + r.below(3)) };
        TCP.wake(c, generation);
        if own {
            self.links[k].wakes += 1;
            crate::common::runner::reached("tcp: a receive's connection woken");
        } else if l.done {
            crate::common::runner::reached("tcp: a closed connection's slot woken by its old generation");
        }
    }

    /// The floor link `k`'s program asks for, asked: taken for a value
    /// from a link's 20 ms to the 200 every connection starts with, and
    /// then the connection's -- refused for any other, which leaves the
    /// connection's as it was. A connection the program has just been
    /// given has the 200 every one starts with, whatever its slot's last
    /// connection had.
    fn give_floor(&mut self, k: usize, first: bool) {
        let Some(c) = self.links[k].conn else { return };
        let before = self.slot(k).map(|s| s.min_rto_ms);
        if first {
            invariant!(before.is_none_or(|b| b == MIN_RTO_MS), "connection {} starts with a floor of {:?} ms for \
                       its timeout", k, before);
        }
        let Some(ms) = self.links[k].floor else { return };
        let taken = TCP.set_rto_floor(c, ms);
        let valid = (LINK_MIN_RTO_MS..=MIN_RTO_MS).contains(&ms);
        invariant!(taken == valid, "set_rto_floor answered {} for {} ms", taken, ms);
        if taken {
            crate::common::runner::reached("tcp: a connection given a floor of its own");
        }
        let after = self.slot(k).map(|s| s.min_rto_ms);
        let want = if taken { Some(ms) } else { before };
        invariant!(after == want, "connection {}'s floor is {:?} ms after set_rto_floor({}) answered {}, {:?} before",
                   k, after, ms, taken, before);
        if !taken {
            self.links[k].floor = None;
        }
    }

    fn received(&mut self, k: usize, n: isize, data: &[u8]) {
        if crate::machine::ECHO_TRACE.load(std::sync::atomic::Ordering::Relaxed) {
            let slot = self.slot(k).map(|c| format!("{} rcv {}", c.state.name(), c.recv_used));
            eprintln!("[{:>12}] connection {} (port {}): recv answered {} after {} bytes; the machine's end {:?}",
                      sched::now() / 1000, k, self.links[k].port, n, self.links[k].got, slot);
        }
        let e = self.ep(&self.links[k]);
        let (tainted, peer_fin, reset, silent) = match e {
            Some(e) => {
                let ep = &self.w.peers.tcp.eps[e];
                (ep.tainted, ep.fin_seq.map(|_| ep.queued), ep.reset, ep.silent)
            }
            None => (false, None, None, false),
        };
        if n == net::tcp::RECV_ERROR {
            invariant!(tainted || self.links[k].fragile || silent || reset.is_some(),
                       "connection {}'s receive failed on an intact stream", k);
            invariant!(self.slot(k).is_some_and(|c| c.state == net::tcp::State::Closed),
                       "connection {}'s receive failed while still open", k);
            return;
        }
        let l = &mut self.links[k];
        invariant!(n >= 0 || n == net::tcp::RECV_TIMEOUT, "recv answered {}", n);
        if n > 0 {
            invariant!(!l.eof, "connection {} read {} bytes after the end of its stream", k, n);
            if !tainted {
                for (i, &b) in data.iter().enumerate() {
                    let off = l.got + i as u64;
                    invariant!(b == tcpm::peer_byte(l.id, off), "byte {} of connection {}'s stream read as {:#04x}, \
                               the peer wrote {:#04x}", off, l.id, b, tcpm::peer_byte(l.id, off));
                }
                let queued = e.map_or(0, |e| self.w.peers.tcp.eps[e].queued);
                invariant!(l.got + n as u64 <= queued, "connection {} read past what the peer wrote: {} of {}", l.id,
                           l.got + n as u64, queued);
            }
            l.got += n as u64;
        } else if n == 0 {
            /* A clean end of stream must agree with the peer's FIN. */
            l.eof = true;
            if !tainted && !l.fragile && !silent && reset.is_none() {
                match peer_fin {
                    Some(at) => invariant!(l.got == at, "connection {} (the peer's port {}) read the end of its stream \
                                           after {} bytes, the peer's FIN coming after {}", l.id, l.port, l.got, at),
                    None => panic!("invariant: connection {} (the peer's port {}) read the end of its stream after {} \
                                    bytes, the peer having sent no FIN nor reset it", l.id, l.port, l.got),
                }
            }
        }
    }

    /* ---- the attacker ---- */

    /// A segment from outside the connection: the peer's addresses and
    /// ports, and whatever else the attacker picks -- from outside every
    /// window, which must change nothing, or anywhere, which may.
    /// A guest on eth1 -- behind the hypervisor's switch -- sends a SYN to a
    /// port the machine listens on, at eth1's address or at eth0's: a
    /// listener takes connections that arrive on its own device alone, so
    /// the machine answers with a reset, and its SYN-ACK goes out on
    /// neither wire. (A guest once reached nos's sshd so, and four
    /// connections that never logged in held every slot for logging in.)
    /// A segment of the stranger's, at a listener or at a port nobody
    /// listens on, of any kind. A SYN a listener answers makes a connection
    /// the stranger never completes, which must be given up half open
    /// (`check_tcp_timer`); and from the allowlisted port, while no list
    /// admitted the stranger, nothing at all may come back (`Wire`).
    fn stranger(&mut self, r: &mut Input) {
        let port = if r.u8() < 32 { CLOSED_PORT } else { r.pick(&LISTEN_PORTS) };
        let flags = r.pick(&[seg::SYN, seg::SYN, seg::ACK_FLAG, seg::SYN | seg::ACK_FLAG, seg::FIN | seg::ACK_FLAG,
                             seg::RST, seg::ACK_FLAG | seg::PSH]);
        let data = if flags & seg::PSH != 0 { noise(r.u32(), r.below(100) as usize) } else { Vec::new() };
        let sport = STRANGER_PORT_BASE + r.below(1000) as u16;
        let s = frames::tcp(STRANGER_IP, ETH0_IP, sport, port, r.u32(), r.u32(), flags, 65535, &frames::mss(1460),
                            &data, Sum::Right);
        self.w.net.inject(frames::ipv4(ETH0_MAC, STRANGER_MAC, &Ip::new(STRANGER_IP, ETH0_IP, IP_PROTO_TCP), &s));
        self.w.pump();
        if port == ALLOW_PORT && !self.w.peers.admitted.contains(&STRANGER_IP) {
            crate::common::runner::reached("tcp: a stranger's segment at the allowlisted port");
        }
    }

    /// A flood from the stranger at a port nobody listens on: hundreds of
    /// SYNs at once, each a reset the machine owes -- held to the stack's
    /// limit (`reset_allowed`): no more than its burst and its rate let
    /// through, every SYN either answered or counted held, and none held
    /// that the bucket had room for after a quiet second. Into the NIC a
    /// pool's worth at a time, past the link: the limit is what is tested,
    /// not the link's losses or the pool's size.
    fn flood(&mut self, r: &mut Input) {
        /* With the NIC's transmit stalled the resets wait in its queue:
         * the limit is the stack's, and nothing would show it */
        if crate::machine::nic::wire().stalled[0] {
            return;
        }
        let n = r.pick(&[50u64, 199, 201, 400, 1000]);
        /* A quiet second, the bucket as full as the resets of it leave it */
        let mark = self.w.net.sent.len();
        self.w.run_for(1200 * MS);
        let before = resets(&self.w.net.sent[mark..], |_, _| true);
        let held = TCP.stats().rst_held;
        let begun = sched::now();
        let mark = self.w.net.sent.len();
        for chunk in 0..n.div_ceil(64) {
            for i in chunk * 64..(chunk * 64 + 64).min(n) {
                let s = frames::tcp(STRANGER_IP, ETH0_IP, STRANGER_PORT_BASE + i as u16, CLOSED_PORT,
                                    0x1000_0000 + i as u32, 0, seg::SYN, 65535, &[], &[], Sum::Right);
                let f = frames::ipv4(ETH0_MAC, STRANGER_MAC, &Ip::new(STRANGER_IP, ETH0_IP, IP_PROTO_TCP), &s);
                crate::machine::nic::wire().inbound[0].push_back(f);
            }
            sched::softirq_raise(kcore::softirq::TYPE_NET_RX);
            self.w.pump();
        }
        let took_us = (sched::now() - begun) / 1000;
        let out = &self.w.net.sent[mark..];
        let answered = resets(out, |dst, port| dst == STRANGER_IP && port == CLOSED_PORT);
        let others = resets(out, |dst, port| !(dst == STRANGER_IP && port == CLOSED_PORT));
        let held = (TCP.stats().rst_held - held) as u64;
        invariant!(answered + held >= n, "a flood of {} SYNs at a closed port: {} answered, {} held -- the rest \
                   neither", n, answered, held);
        let most = RST_BURST + took_us / RST_INTERVAL_US + 1;
        invariant!(answered <= most, "a flood of {} SYNs at a closed port answered with {} resets in {} us: the \
                   limit lets {} through", n, answered, took_us, most);
        let least = n.min(RST_BURST.saturating_sub(before + others));
        invariant!(answered >= least, "a flood of {} SYNs at a closed port answered with {} resets after a quiet \
                   second that sent {} and {} meanwhile: the bucket had room for {}", n, answered, before, others,
                   least);
        if held > 0 {
            crate::common::runner::reached("tcp: a flood's resets held to the limit");
        }
    }

    /// More connections than the machine has slots, one after another, from
    /// the stranger to a listener of the churn's own: each accepted by the
    /// machine's program and closed by it first, so that each waits out its
    /// close in TIME-WAIT, and each answered with a SYN-ACK though every slot
    /// is taken -- a slot taken back from one let go of (`Tcp::reclaim`).
    /// Before, a client that did this through `hv forward`, whose relay
    /// closes first, held every slot the machine had a minute at a time,
    /// and the machine turned everyone away. A SYN the machine drops while
    /// it frees a bulk buffer for it is sent again after a sweep.
    fn churn(&mut self) {
        if crate::machine::nic::wire().stalled[0] {
            return;
        }
        let n = net::tcp::MAX_CONNECTIONS as u16 + 8;
        let Some(next) = self.churn_port.checked_add(n) else { return };
        let Some(l) = TCP.listen(&self.nic, CHURN_PORT) else { return };
        let base = core::mem::replace(&mut self.churn_port, next);
        let before = TCP.stats().reclaimed;
        /* The slots taken back may be of connections the input's programs
         * let go of, closing still: theirs may end in a reset now. */
        for link in self.links.iter_mut() {
            link.fragile = true;
        }
        /* The machine's segment to the stranger's `sport` with `flags`
         * among its own, from `mark` on in what it sent */
        fn find(sent: &[Vec<u8>], sport: u16, flags: u8) -> Option<(u32, u32)> {
            sent.iter().filter_map(|f| crate::world::check::ipv4_parts(f)).find_map(|p| {
                (p.proto == IP_PROTO_TCP && p.dst == STRANGER_IP && p.l4.len() >= seg::HDR_LEN
                    && seg::dst_port(p.l4) == sport && seg::flags(p.l4) & flags == flags)
                    .then(|| (seg::seq(p.l4), seg::ack(p.l4)))
            })
        }
        /* Into the NIC past the link, as the flood's: what is tested is the
         * pool, not the link's losses */
        let send = |w: &mut World<Wire>, sport: u16, seq: u32, ack: u32, flags: u8| {
            let s = frames::tcp(STRANGER_IP, ETH0_IP, sport, CHURN_PORT, seq, ack, flags, 65535, &frames::mss(1460),
                                &[], Sum::Right);
            let f = frames::ipv4(ETH0_MAC, STRANGER_MAC, &Ip::new(STRANGER_IP, ETH0_IP, IP_PROTO_TCP), &s);
            crate::machine::nic::wire().inbound[0].push_back(f);
            sched::softirq_raise(kcore::softirq::TYPE_NET_RX);
            w.pump();
        };
        for i in 0..n {
            let sport = base + i;
            let iss = 0x4000_0000u32.wrapping_add(u32::from(i) << 16);
            let mut mark = self.w.net.sent.len();
            send(&mut self.w, sport, iss, 0, seg::SYN);
            let mut synack = find(&self.w.net.sent[mark..], sport, seg::SYN | seg::ACK_FLAG);
            if synack.is_none() {
                /* Dropped this once while a bulk buffer goes back: a sweep,
                 * and the SYN again, as a peer sends it again */
                self.w.run_for((net::tcp::SWEEP_MS + 50) * MS);
                mark = self.w.net.sent.len();
                send(&mut self.w, sport, iss, 0, seg::SYN);
                synack = find(&self.w.net.sent[mark..], sport, seg::SYN | seg::ACK_FLAG);
            }
            let held: Vec<(u16, net::tcp::State)> = (0..net::tcp::MAX_CONNECTIONS)
                .filter_map(|k| TCP.snapshot(k).map(|c| (c.local_port, c.state))).collect();
            invariant!(synack.is_some(), "the churn's connection {} of {} got no SYN-ACK, {} slots in use and {} \
                       taken back: one closed first and waiting out its close held a slot a new connection was \
                       refused -- {:?}", i + 1, n, held.len(), TCP.stats().reclaimed - before, held);
            let Some((m_iss, _)) = synack else { return };
            send(&mut self.w, sport, iss.wrapping_add(1), m_iss.wrapping_add(1), seg::ACK_FLAG);
            let Some(c) = TCP.accept(l, 1) else {
                invariant!(false, "the churn's connection {} was not accepted after its handshake", i + 1);
                return;
            };
            mark = self.w.net.sent.len();
            TCP.close(c);
            self.w.pump();
            let Some((fin_seq, _)) = find(&self.w.net.sent[mark..], sport, seg::FIN) else {
                invariant!(false, "the churn's connection {} was closed by its program and sent no FIN", i + 1);
                return;
            };
            /* Its FIN acknowledged and the stranger's own: TIME-WAIT */
            send(&mut self.w, sport, iss.wrapping_add(1), fin_seq.wrapping_add(1), seg::FIN | seg::ACK_FLAG);
        }
        TCP.close(l);
        self.w.pump();
        if TCP.stats().reclaimed > before {
            crate::common::runner::reached("tcp: a slot taken back from one closing, every one taken");
        }
    }

    /// The allowlisted listener's list changed: another of the input's, or
    /// anyone. What the listener holds already stays.
    fn set_allow(&mut self, r: &mut Input) {
        let Some(l) = self.listeners.iter().find(|(p, _)| *p == ALLOW_PORT).and_then(|(_, l)| *l) else { return };
        let list = if r.u8() < 48 { None } else { Some(allow_list(r, self.peer_ip)) };
        let valid = list.as_deref().map_or(true, allow_valid);
        let done = TCP.set_allowed(l, list.as_deref());
        invariant!(done == valid, "set_allowed answered {} for {:?}", done,
                   list.as_ref().map(|l| (l.len(), l.iter().map(|n| n.1).max())));
        if done {
            self.w.peers.allow_now(list, self.peer_ip);
        }
        check_allow(l, &self.w.peers.allow, self.peer_ip, r);
    }

    fn guest_syn(&mut self, r: &mut Input) {
        if self.guest.is_none() {
            return;
        }
        let port = r.pick(&LISTEN_PORTS);
        let dst = if r.bool() { ETH1_IP } else { ETH0_IP };
        let sport = GUEST_PORT_BASE + r.below(1000) as u16;
        let s = frames::tcp(GUEST_IP, dst, sport, port, r.u32(), 0, seg::SYN, 65535, &frames::mss(1460), &[],
                            Sum::Right);
        let f = frames::ipv4(ETH1_MAC, GUEST_MAC, &Ip::new(GUEST_IP, dst, IP_PROTO_TCP), &s);
        let sent_before = self.w.net.sent.len();
        crate::machine::nic::wire().inbound[1].push_back(f);
        sched::softirq_raise(kcore::softirq::TYPE_NET_RX);
        self.w.pump();
        let mut out: Vec<Vec<u8>> = crate::machine::nic::wire().out[1].drain(..).collect();
        out.extend(self.w.net.sent[sent_before..].iter().cloned());
        for f in &out {
            let Some(p) = crate::world::check::ipv4_parts(f) else { continue };
            if p.proto != IP_PROTO_TCP || p.dst != GUEST_IP || p.l4.len() < seg::HDR_LEN
                || seg::dst_port(p.l4) != sport
            {
                continue;
            }
            invariant!(seg::flags(p.l4) & (seg::SYN | seg::ACK_FLAG) != seg::SYN | seg::ACK_FLAG,
                       "a guest on eth1 had the machine's SYN-ACK for port {} at {}: a listener on eth0 took a \
                        connection from another device", port, netwire::Ipv4(dst));
        }
        crate::common::runner::reached("tcp: a guest's SYN on another device, refused");
    }

    fn inject(&mut self, r: &mut Input) {
        let eps = &self.w.peers.tcp.eps;
        if eps.is_empty() {
            return;
        }
        let e = r.below(eps.len() as u64) as usize;
        let ep = &eps[e];
        if ep.st == S::SynSent {
            return;
        }
        /* A blind reset (RFC 5961 3): past the edge of everything the peer
         * has sent, so never at the machine's RCV.NXT, and in its window as
         * often as not -- a number an attacker lands on once in 2^32 over
         * the window. Answered, never obeyed: it changes nothing. */
        if r.u8() < 48 {
            let seq = ep.snd_nxt.wrapping_add(1 + r.below(4096) as u32);
            let s = frames::tcp(ep.ip, ep.mip, ep.port, ep.mport, seq, 0, seg::RST, 0, &[], &[], Sum::Right);
            let f = frames::ipv4(ETH0_MAC, ep.mac, &Ip::new(ep.ip, ep.mip, IP_PROTO_TCP), &s);
            self.w.net.inject(f);
            crate::common::runner::reached("tcp: a blind reset past the edge of the window");
            return;
        }
        let far = r.u8() < 160;
        let any = r.u8() & 0x3F;
        let flags = r.pick(&[seg::ACK_FLAG, seg::ACK_FLAG | seg::PSH, seg::RST, seg::RST | seg::ACK_FLAG, seg::SYN,
                             seg::FIN | seg::ACK_FLAG, seg::SYN | seg::ACK_FLAG, any]);
        // Beyond even a two MiB bulk window.
        let (seq, ack) = if far {
            let away = 0x0040_0000 + r.below(0x3000_0000) as u32;
            let seq = if r.bool() { ep.snd_nxt.wrapping_add(away) } else { ep.snd_una.wrapping_sub(away) };
            let away = 0x0040_0000 + r.below(0x3000_0000) as u32;
            let ack = if r.bool() { ep.rcv_nxt.wrapping_add(away) } else { ep.rcv_nxt.wrapping_sub(away) };
            (seq, ack)
        } else {
            let seq = ep.snd_nxt.wrapping_add(r.below(20000) as u32).wrapping_sub(10000);
            let ack = ep.rcv_nxt.wrapping_add(r.below(20000) as u32).wrapping_sub(10000);
            (seq, ack)
        };
        let window = r.pick(&[0u16, 1, 65535, 8192]);
        let data = crate::input::noise(r.u32(), r.pick(&[0usize, 0, 1, 100, 1400]));
        let s = frames::tcp(ep.ip, ep.mip, ep.port, ep.mport, seq, ack, flags, window, &[], &data, Sum::Right);
        let f = frames::ipv4(ETH0_MAC, ep.mac, &Ip::new(ep.ip, ep.mip, IP_PROTO_TCP), &s);
        /* From outside every window it changes nothing -- unless it is a
         * SYN, and the machine has let the connection go: then it is a new
         * one's first segment, wherever it is in the sequence space. */
        if !far || flags & seg::SYN != 0 {
            self.w.peers.tcp.eps[e].tainted = true;
        }
        self.w.net.inject(f);
    }

    /// An ICMP error from a router, quoting a segment the machine sent: the
    /// peer unreachable, or a lie.
    fn icmp_error(&mut self, r: &mut Input) {
        if self.w.peers.seen.is_empty() {
            return;
        }
        let q = self.w.peers.seen[r.below(self.w.peers.seen.len() as u64) as usize].clone();
        let mut quoted = q[14..].to_vec();
        quoted.truncate(r.pick(&[28usize, 40, 60, 20, 8]));
        if r.u8() < 64 && quoted.len() >= 28 {
            /* A quote whose sequence number was never sent */
            let s = netwire::be32(&quoted, 24).wrapping_add(r.u32() | 0x1000_0000);
            netwire::set_be32(&mut quoted, 24, s);
        }
        let code = r.pick(&[icmp::PORT_UNREACH, icmp::PROTO_UNREACH, 1, 0, 4]);
        let m = frames::icmp(icmp::DEST_UNREACH, code, 0, 0, &quoted, if r.u8() < 16 { Sum::Wrong } else { Sum::Right });
        let router = r.pick(&[GW_IP, self.peer_ip]);
        let f = frames::ipv4(ETH0_MAC, GW_MAC, &Ip::new(router, ETH0_IP, IP_PROTO_ICMP), &m);
        /* An error that quotes a live connection's unacknowledged data ends
         * it, as RFC 1122 asks: whatever it names is fragile from here. */
        for l in self.links.iter_mut() {
            l.fragile = true;
        }
        self.w.net.inject(f);
    }
}

/// How much data a TCP frame of the machine's carries: its IP datagram's
/// length less the IP and TCP headers.
fn tcp_payload_len(frame: &[u8]) -> usize {
    const ETH: usize = 14;
    if frame.len() < ETH + 20 + 20 {
        return 0;
    }
    let ip = &frame[ETH..];
    let ihl = usize::from(ip[0] & 0x0F) * 4;
    let total = usize::from(u16::from_be_bytes([ip[2], ip[3]]));
    if ihl < 20 || total < ihl + 20 || ip.len() < ihl + 20 {
        return 0;
    }
    let doff = usize::from(ip[ihl + 12] >> 4) * 4;
    total.saturating_sub(ihl + doff)
}

/// An initial sequence number: anything, and often one about to wrap.
fn iss(r: &mut Input) -> u32 {
    match r.u8() % 4 {
        0 => r.pick(&[0u32, 1, 0x7FFF_FFFF, 0x8000_0000, 0xFFFF_FFFF, 0xFFFF_F000, 0xFFFF_FFF0]),
        _ => r.u32(),
    }
}

pub fn tcp(r: &mut Input) {
    let before = TCP.stats();
    let nic = net::Nic::find("eth0").expect("eth0");
    nic.set_ip(ETH0_IP);
    nic.set_mask(MASK);
    nic.set_gw(GW_IP);

    let far = r.u8() < 64;
    let (peer_ip, peer_mac) = if far { (FAR_IP, GW_MAC) } else { (NEAR_IP, NEAR_MAC) };
    let link = Link::from_input(r);
    /* Now and then the machine's own data lost too, and a lot of it now and
     * then: what its sender's recovery is for */
    let machine_loss = match r.u8() {
        0..=95 => 0,
        96..=223 => 1 + r.below(16) as u32,
        _ => 17 + r.below(48) as u32,
    };
    let lossy = link.loss > 8 || machine_loss > 16;
    let mut lan = Lan::new();
    lan.add(NEAR_IP, NEAR_MAC);
    let choices = r.u64() | 1;
    // Keep the same input sequence for the simulated links. Some
    // machines coalesce and others retain the original receive path.
    if choices & (1 << 60) != 0 { crate::machine::cmd::run("net gro eth0 flows=on"); }
    if choices & (1 << 61) != 0 { crate::machine::cmd::run("net tcp eth0 fast=on"); }
    if choices & (1 << 62) != 0 { crate::machine::cmd::run("net tcp eth0 batch=on"); }
    if choices & (1 << 59) != 0 {
        use std::sync::atomic::Ordering::Relaxed;
        crate::machine::nic::TCP_OFFLOAD.store(true, Relaxed);
        crate::machine::nic::TCP_BULK.store(8, Relaxed);
        crate::machine::cmd::run(if choices & (1 << 63) != 0 {
            "net tcp eth0 save=reuse"
        } else if choices & (1 << 58) != 0 {
            "net tcp eth0 save=share"
        } else {
            "net tcp eth0 save=group"
        });
    }
    match (choices >> 50) & 3 {
        1 => { crate::machine::cmd::run("net tcp eth0 window=1024"); }
        2 => { crate::machine::cmd::run("net tcp eth0 window=2048"); }
        _ => {}
    }
    match (choices >> 53) & 3 {
        1 => { crate::machine::cmd::run("net tx eth0 unlock=move"); }
        2 | 3 => { crate::machine::cmd::run("net tx eth0 unlock=early"); }
        _ => {}
    }
    if choices & (1 << 55) != 0 { crate::machine::cmd::run("net tx eth0 limit=8"); }
    match (choices >> 56) & 3 {
        1 => { crate::machine::cmd::run("net gro eth0 pair"); }
        2 => { crate::machine::cmd::run("net gro eth0 8"); }
        3 => { crate::machine::cmd::run("net gro eth0 64"); }
        _ => {}
    }
    let mut w = World::new(link, Wire { lan, tcp: Tcp::new(peer_ip, peer_mac), seen: Vec::new(), machine_loss,
                                        choices, allow: None, admitted: Vec::new() });
    w.net.expect.ips = vec![ETH0_IP];
    /* The machine's own sequence numbers, when the input says: where they
     * wrap. */
    if r.u8() < 64 {
        let v = iss(r);
        crate::machine::random_queue(&v.to_le_bytes());
    }

    /* The allowlisted listener's list: taken when the kernel would take
     * it, and refused -- no listener at all -- when it is too long or has
     * a prefix past 32 */
    let first_allow = allow_list(r, peer_ip);
    let listeners: Vec<(u16, Option<&'static Conn>)> = LISTEN_PORTS.iter().map(|&p| {
        (p, match p {
            BULK_PORT => TCP.listen_with(&nic, p, LISTEN_BACKLOG, Buffers::Bulk),
            GROW_PORT => TCP.listen_with(&nic, p, LISTEN_BACKLOG, Buffers::Growable),
            ALLOW_PORT => TCP.listen_allowed(&nic, p, LISTEN_BACKLOG, Buffers::Small, &first_allow),
            _ => TCP.listen(&nic, p),
        })
    }).collect();
    let allow_listener = listeners.iter().find(|(p, _)| *p == ALLOW_PORT).and_then(|(_, l)| *l);
    invariant!(allow_listener.is_some() == allow_valid(&first_allow), "listen_allowed answered {} for a list of {} \
               networks, prefixes {:?}", allow_listener.is_some(), first_allow.len(),
               first_allow.iter().map(|n| n.1).collect::<Vec<_>>());
    w.peers.allow_now(allow_listener.map(|_| first_allow), peer_ip);
    if let Some(l) = allow_listener {
        check_allow(l, &w.peers.allow, peer_ip, r);
    }
    /* Now and then the second device: the hypervisor's switch, with a guest
     * behind it. Before the traffic starts, one port listens on both devices. */
    let guest = if r.u8() < 96 {
        net::register("eth1", ETH1_MAC, &crate::machine::nic::DRIVERS[1], (), ()).inspect(|eth1| {
            eth1.set_ip(ETH1_IP);
            eth1.set_mask(MASK);
        })
    } else {
        None
    };
    if let Some(eth1) = guest {
        invariant!(TCP.listen(&nic, LISTEN_PORTS[0]).is_none(),
                   "a second listener on one device's port was allowed");
        let second = TCP.listen(&eth1, LISTEN_PORTS[0]);
        invariant!(second.is_some(), "one port could not listen on two devices");
        if let Some(l) = second {
            TCP.close(l);
        }
        crate::common::runner::reached("tcp: one port listened on two devices");
    }
    let mut st = State { w, links: Vec::new(), listeners, accepts: Vec::new(), next_peer_port: PEER_PORT_BASE,
                         next_src_port: PEER_SRC_BASE, nic, peer_ip, accepted: BTreeMap::new(), lossy, guest,
                         churn_port: CHURN_PORT_BASE };

    while let Some(op) = r.op(26) {
        let k = if st.links.is_empty() { 0 } else { r.below(st.links.len() as u64) as usize };
        let some = !st.links.is_empty();
        match op {
            0 | 1 if st.links.len() >= 24 => {}
            0 => st.connect(r),
            1 => st.peer_connect(r),
            2 => st.accept(r),
            3..=7 if !some => {}
            3 | 4 => st.send(r, k),
            5 | 6 => st.recv(r, k),
            7 => {
                if r.u8() < 64 {
                    st.close(k, r.u8() < 64);
                }
            }
            8 | 9 => {
                if let Some(e) = st.links.get(k).and_then(|l| st.ep(l)) {
                    let n = r.pick(&[1u64, 100, 1460, 5000, 30000]);
                    st.w.peers.tcp.write(&mut st.w.net, e, n);
                }
            }
            10 => {
                if let Some(e) = st.links.get(k).and_then(|l| st.ep(l)) {
                    /* Now and then the peer lets go of what it kept past a
                     * hole, and SACKed (RFC 2018 8) */
                    if r.u8() < 16 {
                        st.w.peers.tcp.renege(e);
                    } else {
                        let n = r.pick(&[1u32, 500, 8192, 65535]);
                        st.w.peers.tcp.read(&mut st.w.net, e, n);
                    }
                }
            }
            11 => {
                if r.u8() >= 64 {
                    continue;
                }
                if let Some(e) = st.links.get(k).and_then(|l| st.ep(l)) {
                    if r.u8() < 32 {
                        st.w.peers.tcp.abort(&mut st.w.net, e);
                    } else {
                        st.w.peers.tcp.close(&mut st.w.net, e);
                    }
                }
            }
            12 => {
                /* The peer goes quiet, or comes back. */
                if r.u8() >= 32 {
                    continue;
                }
                if let Some(e) = st.links.get(k).and_then(|l| st.ep(l)) {
                    let ep = &mut st.w.peers.tcp.eps[e];
                    ep.silent = !ep.silent;
                    st.links[k].fragile = true;
                    st.w.peers.tcp.output(&mut st.w.net, e);
                }
            }
            13 => st.inject(r),
            14 => {
                if r.u8() < 64 {
                    st.icmp_error(r);
                }
            }
            15 => {
                /* A listener closed, with an accept perhaps waiting on it. */
                if r.u8() >= 16 {
                    continue;
                }
                let i = r.below(st.listeners.len() as u64) as usize;
                if let Some(l) = st.listeners[i].1.take() {
                    TCP.close(l);
                    /* Its port is a closed one now: a reset from it to
                     * anyone is a closed port's */
                    if st.listeners[i].0 == ALLOW_PORT {
                        let peer_ip = st.peer_ip;
                        st.w.peers.allow_now(None, peer_ip);
                    }
                }
            }
            16 => {
                /* The NIC's ring fills, or drains. */
                if r.u8() >= 16 {
                    continue;
                }
                let stalled = crate::machine::nic::wire().stalled[0];
                crate::machine::nic::stall(0, !stalled);
                /* Nothing the machine sends leaves meanwhile: any of its
                 * connections may give up on its peer. */
                for l in st.links.iter_mut() {
                    l.fragile = true;
                }
            }
            17 => st.guest_syn(r),
            18 => st.stranger(r),
            19 if r.u8() < 24 => st.flood(r),
            23 if r.u8() < 16 => st.churn(),
            20 => st.set_allow(r),
            22 if some => st.wake(r, k),
            24 if some => st.grow(r, k),
            21 => {
                /* A program gives its connection another floor, mid-way */
                if let Some(l) = st.links.get_mut(k) {
                    if l.conn.is_some() && !l.done {
                        l.floor = floor(r);
                        st.give_floor(k, false);
                    }
                }
            }
            _ => {
                /* Time: mostly a little, now and then long enough for a
                 * timer to run out -- a connect's, TIME-WAIT, the
                 * retransmits' give-up. */
                let step = match r.u8() % 16 {
                    0 => 0,
                    1..=9 => r.below(300) * MS,
                    10..=14 => r.below(5000) * MS,
                    _ => r.below(70) * SEC,
                };
                st.w.run_for(step);
            }
        }
        st.w.pump();
        st.harvest();
        super::check_tcp_timer();
    }

    /* What the senders made of their losses: for the coverage report */
    let after = TCP.stats();
    for (n, what) in [(after.recoveries - before.recoveries, "tcp: a recovery RACK found the loss for"),
                      (after.timeouts - before.timeouts, "tcp: a timeout's recovery on a connection that takes SACK"),
                      (after.spurious - before.spurious, "tcp: a timeout found spurious, an original delivered after it"),
                      (after.probes - before.probes, "tcp: a loss probe"),
                      (after.undos - before.undos, "tcp: a recovery undone, every copy D-SACKed"),
                      (after.dsacks - before.dsacks, "tcp: a D-SACK taken"),
                      (after.reneged - before.reneged, "tcp: a peer found to have reneged")] {
        if n != 0 {
            crate::common::runner::reached(what);
        }
    }
    wind_down(&mut st);
}

/// How many SACK blocks the peer's acknowledgements carry at most: as many
/// as fit, mostly; fewer; or none at all -- a peer that agreed to SACK and
/// says nothing of it.
fn sack_blocks(r: &mut Input) -> usize {
    r.pick(&[4usize, 4, 4, 3, 2, 1, 0])
}

/// How often the peer lets go of what it kept past a hole and SACKed:
/// mostly never, as a receiver with the memory does.
fn renege_every(r: &mut Input) -> u32 {
    r.pick(&[0u32, 0, 0, 0, 0, 2, 5, 20])
}

/// The machine's end of each connection whose peer has let its end go --
/// reset it, or given up on it -- while the machine's reset or the peer's
/// never arrived: reset by the peer's host, as it would the next segment it
/// had from it, once. Without it a machine that neither sends nor is sent
/// anything keeps a connection to nobody for good, as TCP does with no
/// keepalive -- which is what it is meant to do.
fn reset_abandoned(st: &mut State, told: &mut Vec<bool>) {
    told.resize(st.w.peers.tcp.eps.len(), false);
    for e in 0..st.w.peers.tcp.eps.len() {
        let ep = &st.w.peers.tcp.eps[e];
        if told[e] || ep.st != S::Closed || !matches!(ep.reset, Some(tcpm::Reset::ByPeer) | Some(tcpm::Reset::GaveUp)) {
            continue;
        }
        told[e] = true;
        /* At the machine's own edge: what its program has read and what it
         * holds unread is all it has taken of the stream -- more than the
         * peer knows was taken, when the machine's acknowledgements were
         * lost. */
        let id = ep.id;
        let Some(k) = st.links.iter().position(|l| l.id == id) else { continue };
        let held = st.slot(k).map_or(0, |c| c.recv_used as u64);
        let edge = ep.iss.wrapping_add(1).wrapping_add((st.links[k].got + held) as u32);
        let s = frames::tcp(ep.ip, ep.mip, ep.port, ep.mport, edge, 0, seg::RST, 0, &[], &[], Sum::Right);
        let f = frames::ipv4(ETH0_MAC, ep.mac, &Ip::new(ep.ip, ep.mip, IP_PROTO_TCP), &s);
        st.w.net.inject(f);
        st.links[k].fragile = true;
    }
}

/// The input is over: everyone finishes what they have, over a good link,
/// and then the machine must hold nothing -- and every stream that ended
/// the ordinary way must have arrived whole.
fn wind_down(st: &mut State) {
    st.w.net.link = Link::perfect();
    st.w.peers.lan.deaf = 0;
    crate::machine::nic::stall(0, false);
    for e in 0..st.w.peers.tcp.eps.len() {
        if st.w.peers.tcp.eps[e].silent {
            st.w.peers.tcp.eps[e].silent = false;
            for l in st.links.iter_mut().filter(|l| l.id == st.w.peers.tcp.eps[e].id) {
                l.fragile = true;
            }
            /* Back: what it held while it was away goes out now. */
            st.w.peers.tcp.output(&mut st.w.net, e);
        }
    }

    /* The calls under way end: the peer reads everything and closes, so a
     * send or a recv waiting on it returns; the listeners close, so an
     * accept does. */
    /* A peer that offered no room at all offers some now: a call blocked
     * on its window would otherwise be blocked for good, as it is meant
     * to be. Room its window can say, too: one that scales by 2^14 says
     * 8 KiB as nothing at all. */
    for ep in st.w.peers.tcp.eps.iter_mut() {
        ep.rcv_cap = ep.rcv_cap.max(8192).max(2 << ep.rcv_shift);
    }
    /* A peer that has let its end go -- reset it, or given up on it --
     * while the machine's reset or the peer's never arrived: its host
     * resets the machine's end, now or when the peer gives up -- one back
     * from away may still have retransmits to run out first. */
    let mut told = Vec::new();
    reset_abandoned(st, &mut told);
    /* Sixty seconds, and on for as long as the calls still waiting are
     * getting somewhere: a transfer to a peer that takes a hundred bytes
     * at a time, one retransmit a second, is slow, not stuck. */
    let mut end = sched::now() + 60 * SEC;
    let give_up = sched::now() + 3600 * SEC;
    let progress = |st: &State| -> u64 {
        TCP.stats().tx as u64 + st.w.peers.tcp.eps.iter().map(|e| e.got).sum::<u64>()
    };
    let mut seen = progress(st);
    loop {
        for e in 0..st.w.peers.tcp.eps.len() {
            let unread = st.w.peers.tcp.eps[e].unread;
            st.w.peers.tcp.read(&mut st.w.net, e, unread);
            if st.w.peers.tcp.eps[e].open() && !st.w.peers.tcp.eps[e].fin_queued {
                st.w.peers.tcp.close(&mut st.w.net, e);
            }
        }
        for (_, l) in st.listeners.iter_mut() {
            if let Some(l) = l.take() {
                TCP.close(l);
            }
        }
        /* Every port a closed one now, the allowlisted one's too */
        let peer_ip = st.peer_ip;
        st.w.peers.allow_now(None, peer_ip);
        st.w.run_for(100 * MS);
        super::check_tcp_timer();
        st.harvest();
        reset_abandoned(st, &mut told);
        let busy = st.links.iter().any(|l| l.call.is_some()) || !st.accepts.is_empty();
        if !busy {
            break;
        }
        if sched::now() >= end {
            let now_seen = progress(st);
            if now_seen == seen || sched::now() >= give_up {
                break;
            }
            seen = now_seen;
            end = sched::now() + 60 * SEC;
        }
    }
    for k in 0..st.links.len() {
        let l = &st.links[k];
        /* A connection the attacker had a hand in may be one it holds open:
         * its program's call may wait on it for good, as it would on a real
         * peer that never sends -- and its slot is kept as long. */
        if st.ep(l).is_some_and(|e| st.w.peers.tcp.eps[e].tainted) {
            continue;
        }
        if let Some(call) = &l.call {
            let what = match call {
                Call::Connect(_) => "connect",
                Call::Accept(_) => "accept",
                Call::Send(..) => "send",
                Call::Recv(..) => "recv",
            };
            let slot = st.slot(k).map(|c| format!("{} with {} bytes to send, {} in flight, {} to read",
                                                  c.state.name(), c.send_used, c.in_flight, c.recv_used))
                .unwrap_or_else(|| "no slot".into());
            let peer = st.ep(l).map(|e| {
                let ep = &st.w.peers.tcp.eps[e];
                format!("{:?} {:?}, window {} of {}, got {}, queued {}, una {} nxt {} its window {}{}{}", ep.st,
                        ep.reset, ep.rcv_cap.saturating_sub(ep.unread), ep.rcv_cap, ep.got, ep.queued, ep.snd_una,
                        ep.snd_nxt, ep.snd_wnd, if ep.silent { ", silent" } else { "" },
                        if ep.tainted { ", tainted" } else { "" })
            }).unwrap_or_else(|| "none".into());
            panic!("invariant: connection {}'s {} (the peer's port {}) never returned, with the peer closed and \
                    everything read: the machine's end {}; the peer's {}", k, what, l.port, slot, peer);
        }
    }
    invariant!(st.accepts.is_empty(), "an accept never returned, with its listener closed");

    /* Each program reads what is left, to the end of the stream, and
     * closes. */
    for k in 0..st.links.len() {
        let Some(c) = st.idle(k) else { continue };
        if st.ep(&st.links[k]).is_some_and(|e| st.w.peers.tcp.eps[e].tainted) {
            /* A connection the attacker had a hand in: its program gives
             * up on it. */
            st.close(k, true);
            continue;
        }
        if !st.links[k].eof {
            let app = App::spawn("drain", 1, move || {
                let mut all = Vec::new();
                let mut buf = vec![0u8; 4096];
                loop {
                    let n = TCP.recv(c, &mut buf, 30_000);
                    if n <= 0 {
                        return (n, all);
                    }
                    all.extend_from_slice(&buf[..n as usize]);
                }
            });
            st.w.wait_app(&app, 60 * SEC);
            let (n, data) = app.take().unwrap_or_else(|| panic!("invariant: connection {} never read the end of its \
                                                                 stream", k));
            if !data.is_empty() {
                st.received(k, data.len() as isize, &data);
            }
            st.received(k, n, &[]);
        }
        st.close(k, false);
    }

    /* Long enough for every retransmit and TIME-WAIT to run out -- and
     * then for as long as the machine is still getting somewhere: a
     * connection that ends slowly, a segment of one byte a second to a
     * peer that asked for no more, is not one kept for good. The peers
     * read everything meanwhile. */
    let mut sent = TCP.stats().tx;
    let give_up = sched::now() + 4 * 3600 * SEC;
    for round in 0.. {
        for e in 0..st.w.peers.tcp.eps.len() {
            let unread = st.w.peers.tcp.eps[e].unread;
            st.w.peers.tcp.read(&mut st.w.net, e, unread);
        }
        st.w.run_for(if round == 0 { 180 * SEC } else { 60 * SEC });
        super::check_tcp_timer();
        let busy = (0..net::tcp::MAX_CONNECTIONS).any(|i| TCP.snapshot(i).is_some());
        let now_sent = TCP.stats().tx;
        if !busy || now_sent == sent || sched::now() >= give_up {
            break;
        }
        sent = now_sent;
    }

    for l in &st.links {
        let Some(e) = st.ep(l) else { continue };
        let ep = &st.w.peers.tcp.eps[e];
        if ep.tainted || l.fragile || l.aborted || ep.reset.is_some() || l.conn.is_none() {
            continue;
        }
        /* Closed the ordinary way at both ends: every byte the program
         * sent reached the peer, and every byte the peer sent the
         * program. */
        invariant!(ep.got == l.sent, "connection {}: the machine's program sent {} bytes, the peer got {} before the \
                   FIN", l.id, l.sent, ep.got);
        if l.eof {
            invariant!(l.got == ep.queued, "connection {}: the peer sent {} bytes, the machine's program read {} to the \
                       end of the stream", l.id, ep.queued, l.got);
        }
    }
    /* What the attacker may be holding open: the machine's end of a
     * connection it had a hand in, and a program's call waiting on one. */
    let held: Vec<(u16, u16)> = st.w.peers.tcp.eps.iter().filter(|e| e.tainted).map(|e| (e.mport, e.port)).collect();
    let waiting: Vec<usize> = st.links.iter()
        .filter(|l| st.ep(l).is_some_and(|e| st.w.peers.tcp.eps[e].tainted))
        .filter_map(|l| match &l.call {
            Some(Call::Send(app, _)) => Some(app.task()),
            Some(Call::Recv(app, _)) => Some(app.task()),
            Some(Call::Connect(app)) => Some(app.task()),
            _ => None,
        })
        .collect();
    super::audit_but(&held, &waiting);
}
