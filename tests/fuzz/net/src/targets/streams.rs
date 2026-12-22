//! Fixed TCP receive and neighbour cases. Control exactly which segment
//! carries each byte, including the ACK completing a passive open.

use crate::machine::{nic, sched, ETH0_MAC};
use crate::world::check::ipv4_parts;
use crate::world::frames::{self, Ip, Sum};
use crate::world::{Link, Net, Peers, World, ETH0_IP, GW_IP, GW_MAC, MASK};
use crate::Input;
use net::tcp::{Conn, State, RECV_ERROR, TCP};
use netwire::{eth, tcp as seg, IP_PROTO_TCP};

const SEC: u64 = 1_000_000_000;
const IP: u32 = 0x0A00_0264;
const MAC: [u8; 6] = [2, 0, 0, 0, 0, 100];
const PORT: u16 = 7001;
const ACK: u8 = seg::ACK_FLAG;
const FIN: u8 = ACK | seg::FIN;

struct Client;

impl Peers for Client {
    fn on_frame(&mut self, _: &mut Net, _: &[u8]) {}
}

fn interface() -> net::Nic {
    let dev = net::Nic::find("eth0").unwrap();
    dev.set_ip(ETH0_IP);
    dev.set_mask(MASK);
    dev.set_gw(GW_IP);
    dev
}

fn receive(w: &mut World<Client>, port: u16, seq: u32, ack: u32, flags: u8, bytes: &[u8]) {
    let opts = if flags & seg::SYN != 0 { frames::mss(1460) } else { vec![] };
    let s = frames::tcp(IP, ETH0_IP, port, PORT, seq, ack, flags, u16::MAX, &opts, bytes, Sum::Right);
    w.net.inject(frames::ipv4(ETH0_MAC, MAC, &Ip::new(IP, ETH0_IP, IP_PROTO_TCP), &s));
    w.pump();
}

/// The machine's first data sequence number.
fn syn(w: &mut World<Client>, port: u16, first: u32) -> u32 {
    receive(w, port, first.wrapping_sub(1), 0, seg::SYN, &[]);
    let reply = ipv4_parts(w.net.sent.last().unwrap()).unwrap().l4;
    assert_eq!(seg::flags(reply), seg::SYN | ACK);
    assert_eq!(seg::ack(reply), first);
    seg::seq(reply).wrapping_add(1)
}

fn state(conn: &'static Conn) -> State {
    TCP.snapshot(TCP.slot_index(conn).unwrap()).unwrap().state
}

pub fn stream(_: &mut Input) {
    let dev = interface();
    let mut w = World::new(Link::perfect(), Client);
    let listener = TCP.listen(&dev, PORT).unwrap();
    let mut port = 30000;
    let mut stale = 0;
    for first in [1000u32, u32::MAX - 2] {
        /* Finish the handshake with data, FIN or both. Neither must
         * require a retransmission, even before accept. */
        for (flags, data) in [(ACK, &b"hello"[..]), (FIN, &b""[..]), (FIN, &b"hello"[..])] {
            port += 1;
            let ack = syn(&mut w, port, first);
            receive(&mut w, port, first, ack, flags, data);
            let conn = TCP.accept(listener, 1).unwrap();
            assert_eq!(TCP.rx_cpu(stale), None);
            stale = TCP.word_of(conn);
            assert_eq!(TCP.rx_cpu(stale), Some(sched::cpu()));
            let reply = ipv4_parts(w.net.sent.last().unwrap()).unwrap().l4;
            let closed = flags == FIN;
            assert_eq!(seg::ack(reply), first.wrapping_add(data.len() as u32 + u32::from(closed)));
            assert_eq!(state(conn), if closed { State::CloseWait } else { State::Established });
            let mut buf = [0; 5];
            if !data.is_empty() {
                assert_eq!(TCP.recv(conn, &mut buf, 1), 5);
                assert_eq!(buf, *b"hello");
            }
            if closed {
                assert_eq!(TCP.recv(conn, &mut buf, 1), 0);
            } else {
                // A different input CPU processes 63 valid ACKs and one
                // corrupt frame. Only the next valid group can refresh the
                // sample, and the same slot's previous word stays stale.
                let old = sched::cpu();
                let next = (old + 1) % 4;
                let seq = first.wrapping_add(data.len() as u32);
                let ip = Ip::new(IP, ETH0_IP, IP_PROTO_TCP);
                let packet = |sum| frames::ipv4(ETH0_MAC, MAC, &ip,
                    &frames::tcp(IP, ETH0_IP, port, PORT, seq, ack, ACK, u16::MAX, &[], &[], sum));
                let good = packet(Sum::Right);
                let bad = packet(Sum::Wrong);
                let app = crate::world::App::spawn("tcp/rx", next, move || {
                    for _ in 0..63 {
                        TCP.process(&dev, &good);
                    }
                    TCP.process(&dev, &bad);
                    assert_eq!(TCP.rx_cpu(stale), Some(old));
                    TCP.process(&dev, &good);
                    TCP.rx_cpu(stale)
                });
                w.run_for(SEC / 100);
                assert_eq!(app.take(), Some(Some(next)));
            }
            TCP.abort(conn);
            assert_eq!(TCP.rx_cpu(stale), None);
            w.pump();
        }

        /* A FIN by itself or on the last bytes arrives before the gap
         * closes. Repeat it while waiting, then fill the gap without FIN. */
        for tail in [&b""[..], &b"llo"[..]] {
            port += 1;
            let ack = syn(&mut w, port, first);
            receive(&mut w, port, first, ack, ACK, &[]);
            let conn = TCP.accept(listener, 1).unwrap();
            let gap = 5 - tail.len();
            for _ in 0..2 {
                receive(&mut w, port, first.wrapping_add(gap as u32), ack, FIN, tail);
                assert_eq!(state(conn), State::Established);
                assert_eq!(seg::ack(ipv4_parts(w.net.sent.last().unwrap()).unwrap().l4), first);
            }
            receive(&mut w, port, first, ack, ACK, &b"hello"[..gap]);
            assert_eq!(state(conn), State::CloseWait);
            assert_eq!(seg::ack(ipv4_parts(w.net.sent.last().unwrap()).unwrap().l4), first.wrapping_add(6));
            let mut buf = [0; 5];
            assert_eq!(TCP.recv(conn, &mut buf, 1), 5);
            assert_eq!(buf, *b"hello");
            assert_eq!(TCP.recv(conn, &mut buf, 1), 0);
            TCP.abort(conn);
            w.pump();
        }
    }

    /* A local close may intervene before the hole fills. Acknowledge
     * our FIN either before or after the last missing bytes arrive. */
    for ack_first in [false, true] {
        port += 1;
        let ack = syn(&mut w, port, 1000);
        receive(&mut w, port, 1000, ack, ACK, &[]);
        let conn = TCP.accept(listener, 1).unwrap();
        receive(&mut w, port, 1002, ack, FIN, b"llo");
        let slot = TCP.slot_index(conn).unwrap();
        TCP.close(conn);
        w.pump();
        let fin_ack = ack.wrapping_add(1);
        if ack_first {
            receive(&mut w, port, 1000, fin_ack, ACK, &[]);
            assert_eq!(TCP.snapshot(slot).unwrap().state, State::FinWait2);
        }
        receive(&mut w, port, 1000, if ack_first { fin_ack } else { ack }, ACK, b"he");
        assert_eq!(seg::ack(ipv4_parts(w.net.sent.last().unwrap()).unwrap().l4), 1006);
        if !ack_first {
            assert_eq!(TCP.snapshot(slot).unwrap().state, State::Closing);
            receive(&mut w, port, 1006, fin_ack, ACK, &[]);
        }
        assert_eq!(TCP.snapshot(slot).unwrap().state, State::TimeWait);
    }

    /* All three failure paths drain the bytes received before reporting
     * the error. Only a peer's FIN should give a clean EOF. */
    for failure in ["reset", "icmp", "timeout"] {
        port += 1;
        let ack = syn(&mut w, port, 1000);
        receive(&mut w, port, 1000, ack, ACK, &[]);
        let conn = TCP.accept(listener, 1).unwrap();
        receive(&mut w, port, 1000, ack, ACK, b"hello");
        assert_eq!(TCP.send(conn, b"reply", 1), 5);
        w.pump();
        match failure {
            "reset" => receive(&mut w, port, 1005, ack, seg::RST, &[]),
            "icmp" => TCP.on_icmp_unreachable(&dev, ETH0_IP, PORT, IP, port, ack),
            _ => w.run_for(120 * SEC),
        }
        assert_eq!(state(conn), State::Closed);
        let mut buf = [0; 5];
        assert_eq!(TCP.recv(conn, &mut buf, 1), 5);
        assert_eq!(buf, *b"hello");
        assert_eq!(TCP.recv(conn, &mut buf, 1), RECV_ERROR, "{failure}");
        TCP.close(conn);
    }
    TCP.close(listener);
    w.run_for(SEC);
    bulk_groups(&mut w, dev);
    gro_groups(&mut w, dev);
    mixed_groups(&mut w, dev);
    for kib in [512, 1024, 2048] { gathered_windows(&mut w, dev, kib); }
    wide_fallback(&mut w, dev);
    probe_deadlines(&mut w, dev);
    cumulative_acks(&mut w, dev);
    saved_groups(&mut w, dev);
    send_lanes(&mut w, dev);
    nat_grouping(&mut w, dev);
    super::audit();
}

// Keep a TCP connection open while the device is outside NAT, then
// the uplink, then the inside device, then independent again. All
// four bursts must arrive intact. Only the independent ones may group.
fn nat_grouping(w: &mut World<Client>, dev: net::Nic) {
    use crate::machine::cmd;
    let uplink = net::register("eth1", [2,0,0,0,1,1], &nic::DRIVERS[1], (), ()).unwrap();
    let guests = net::register("hv0", [2,0,0,0,2,1], &nic::DRIVERS[2], (), ()).unwrap();
    uplink.set_ip(0xc000_0202);
    uplink.set_mask(MASK);
    uplink.set_gw(0xc000_0201);
    guests.set_ip(0xc0a8_0101);
    guests.set_mask(MASK);
    let hv0 = kcore::net::Nic::find("hv0").unwrap();
    let eth0 = kcore::net::Nic::find("eth0").unwrap();
    let runs = || -> usize {
        cmd::run("net gro eth0").split_whitespace().find_map(|s| s.strip_prefix("gro_runs=")).unwrap().parse().unwrap()
    };
    cmd::run("net gro eth0 pair");
    let port = 31994;
    let mut seq = 101;
    let listener = TCP.listen_with(&dev, PORT, 1, net::tcp::Buffers::Bulk).unwrap();
    let ack = syn(w, port, seq);
    receive(w, port, seq, ack, ACK, &[]);
    let conn = TCP.accept(listener, 1).unwrap();
    w.pump();

    for step in 0..4 {
        dev.set_gw(if step == 0 { 0 } else { GW_IP });
        let nat = match step {
            0 | 1 => Some(hv0.nat().unwrap()),
            2 => Some(eth0.nat().unwrap()),
            _ => None,
        };
        if let Some(pair) = &nat {
            assert_eq!(pair.outer().ip(), if step == 1 { ETH0_IP } else { uplink.ip() });
        }
        let before = runs();
        for i in 0..8 {
            let bytes = frames::tcp(IP, ETH0_IP, port, PORT, seq, ack, ACK | seg::PSH, 65535, &[],
                                    &[step * 8 + i; 512], Sum::Right);
            w.net.inject(frames::ipv4(ETH0_MAC, MAC, &Ip::new(IP, ETH0_IP, IP_PROTO_TCP), &bytes));
            seq += 512;
        }
        w.pump();
        assert_eq!(runs() > before, step == 0 || step == 3, "GRO at NAT step {step}");
        let mut bytes = [0; 4096];
        let mut used = 0;
        while used < bytes.len() {
            let n = TCP.recv(conn, &mut bytes[used..], 1);
            assert!(n > 0 && n as usize <= bytes.len() - used);
            used += n as usize;
        }
        for (i, chunk) in bytes.chunks_exact(512).enumerate() {
            assert_eq!(chunk, &[step * 8 + i as u8; 512]);
        }
        drop(nat);
    }
    TCP.abort(conn);
    TCP.close(listener);
    w.run_for(SEC);
    cmd::run("net gro eth0 off");
}

// Inspect the armed deadline as well as output on the wire. The host
// scheduler rounds task wakeups to ticks, which can hide an early timer.
fn probe_deadlines(w: &mut World<Client>, dev: net::Nic) {
    const MS: u64 = 1_000_000;
    const SEQ: u32 = 947;
    use crate::machine::cmd;
    let count = |s: &str, key: &str| -> u64 {
        s.split_whitespace().find_map(|p| p.strip_prefix(key)).unwrap().parse().unwrap()
    };
    let before_time = cmd::run("net tcp eth0 timing=on");
    assert_eq!(count(&before_time, "ack_timing="), 1);
    let listener = TCP.listen(&dev, PORT).unwrap();
    for (port, sample, phase, delay) in [
        (32601, 100_000, 900_000, 3),   // minimum 2 ms, late in the tick
        (32602, 1_230_000, 200_000, 3), // round the sum only once
        (32603, 1_230_000, 800_000, 4), // fractional RTT crosses a tick
    ] {
        let mut opts = frames::mss(1460);
        opts.extend(frames::sack_perm());
        let request = frames::tcp(IP, ETH0_IP, port, PORT, SEQ - 1, 0, seg::SYN, 65535, &opts, &[], Sum::Right);
        w.net.inject(frames::ipv4(ETH0_MAC, MAC, &Ip::new(IP, ETH0_IP, IP_PROTO_TCP), &request));
        w.pump();
        let reply = ipv4_parts(w.net.sent.last().unwrap()).unwrap().l4;
        let mut una = seg::seq(reply).wrapping_add(1);
        receive(w, port, SEQ, una, ACK, &[]);
        let conn = TCP.accept(listener, 1).unwrap();
        let info = || TCP.snapshot(TCP.slot_index(conn).unwrap()).unwrap();
        assert!(info().sack && TCP.set_rto_floor(conn, 20));
        // One clean RTT. Then start a flight off the ms boundary.
        assert_eq!(TCP.send(conn, b"r", 1), 1);
        w.run_for(sample);
        una = una.wrapping_add(1);
        receive(w, port, SEQ, una, ACK, &[]);
        assert_eq!(info().rto_ms, 20);
        let start = sched::now().div_ceil(MS) * MS + phase;
        w.run_for(start - sched::now());
        let payload = [0x73; 2 * 1460];
        let before = TCP.stats();
        assert_eq!(TCP.send(conn, &payload, 1), payload.len() as isize);
        w.pump();
        assert_eq!(info().retransmit_at, start / MS + delay, "probe after send, port {port}");
        let middle = una.wrapping_add(1460);
        let end = middle.wrapping_add(1460);
        if port == 32601 {
            // Progress restarts the full wait. A duplicate cannot
            // postpone it, and an ACK before it expires cancels it.
            w.run_for(400_000);
            let progress = sched::now();
            receive(w, port, SEQ, middle, ACK, &[]);
            let due = info().retransmit_at;
            assert_eq!(due, progress / MS + 3);
            w.run_for(MS);
            receive(w, port, SEQ, middle, ACK, &[]);
            assert_eq!(info().retransmit_at, due);
            w.run_for(800_000);
            receive(w, port, SEQ, end, ACK, &[]);
            assert_eq!(info().retransmit_at, 0);
            w.run_for(14 * MS);
            assert_eq!(TCP.stats().probes, before.probes);

            // New sends restart the probe but cannot shift the RTO. As
            // the two meet, even the previous probe must be disarmed.
            let base = sched::now().div_ceil(MS) * MS;
            for i in 0..18 {
                w.run_for(base + i * MS + 300_000 - sched::now());
                if i == 17 {
                    // A redundant ACK at this instant must not cancel
                    // the still eligible probe for the previous send.
                    receive(w, port, SEQ, end, ACK, &[]);
                    assert_eq!(info().retransmit_at, base / MS + 19);
                }
                assert_eq!(TCP.send(conn, b"x", 1), 1);
                assert_eq!(info().retransmit_at, base / MS + i + 3);
            }
            receive(w, port, SEQ, end.wrapping_add(18), ACK, &[]);
            assert_eq!(info().retransmit_at, 0);
            assert_eq!(TCP.stats().probes, before.probes);
        } else {
            // A real missing tail must still be probed before the RTO.
            receive(w, port, SEQ, middle, ACK, &[]);
            let from = w.net.sent.len();
            assert!(w.run_until(sched::now() + 16 * MS, || TCP.stats().probes != before.probes));
            w.pump();
            assert_eq!(w.net.sent.len(), from + 1);
            let s = ipv4_parts(&w.net.sent[from]).unwrap().l4;
            assert_eq!(seg::seq(s), middle);
            assert_eq!(&s[seg::header_len(s)..], &payload[1460..]);
            // Fake completion 40 us ago. Once before the timer fired,
            // once with an empty check strictly after the decision.
            if port == 32603 { w.run_for(100_000); }
            receive(w, port, SEQ, end, ACK, &[]);
            assert_eq!(TCP.stats().probes, before.probes + 1);
        }
        assert_eq!(TCP.stats().timeouts, before.timeouts);
        assert_eq!(info().send_used, 0);
        TCP.abort(conn);
        w.run_for(SEC);
    }
    let after_time = cmd::run("net tcp eth0 timing=off");
    assert_eq!(count(&after_time, "ack_timing="), 0);
    for (name, expected) in [
        ("seen_before=", 1), ("empty_after=", 1), ("uncertain=", 0), ("invalid=", 0),
        ("probes=", 2), ("timeouts=", 0),
    ] {
        assert_eq!(count(&after_time, name) - count(&before_time, name), expected, "{after_time}");
    }
    TCP.close(listener);
    w.run_for(SEC);
}

// Exercise the two sender controls independently of payload coalescing.
// Compare state after each ACK pattern and wrap the bulk segment ring.
fn cumulative_acks(w: &mut World<Client>, dev: net::Nic) {
    use crate::machine::cmd;
    use std::sync::atomic::Ordering::Relaxed;
    let counter = |text: &str, name: &str| -> usize {
        text.split_whitespace().find_map(|p| p.strip_prefix(name)).unwrap().parse().unwrap()
    };
    cmd::run("net gro eth0 pair");
    let mut baseline = None;
    for case in 0..4 {
        let fast = case & 1 != 0;
        let batch = case & 2 != 0;
        cmd::run(if fast { "net tcp eth0 fast=on" } else { "net tcp eth0 fast=off" });
        cmd::run(if batch { "net tcp eth0 batch=on" } else { "net tcp eth0 batch=off" });
        let start = cmd::run("net tcp eth0 verify=on");
        let port = 32500 + case;
        let seq = 177;
        let listener = TCP.listen_with(&dev, PORT, 1, net::tcp::Buffers::Bulk).unwrap();
        let packet = |ack, flags, options: &[u8], data: &[u8], sum| {
            let from = if flags == seg::SYN { seq - 1 } else { seq };
            let s = frames::tcp(IP, ETH0_IP, port, PORT, from, ack, flags, 65535, options, data, sum);
            frames::ipv4(ETH0_MAC, MAC, &Ip::new(IP, ETH0_IP, IP_PROTO_TCP), &s)
        };
        let mut opts = frames::mss(1460);
        opts.extend(frames::sack_perm());
        w.net.inject(packet(0, seg::SYN, &opts, &[], Sum::Right));
        w.pump();
        let mut una = seg::seq(ipv4_parts(w.net.sent.last().unwrap()).unwrap().l4).wrapping_add(1);
        receive(w, port, seq, una, ACK, &[]);
        let conn = TCP.accept(listener, 1).unwrap();
        let info = || TCP.snapshot(TCP.slot_index(conn).unwrap()).unwrap();
        assert!(info().sack);
        let mut states = Vec::new();
        let bytes = vec![45; 4 * 1460];
        for round in 0..270 {
            assert_eq!(TCP.send(conn, &bytes, 100), bytes.len() as isize, "case {case} round {round}");
            // Keep the RTT well above the clock resolution so that a
            // single SACK does not race the RACK reordering threshold.
            w.run_for(1_000_000);
            let end = una.wrapping_add(bytes.len() as u32);
            match round {
                0 => {
                    // A false hardware indication must not exempt a short
                    // ACK or control packet. Audit catches the data error.
                    nic::RX_VERIFIED.store(true, Relaxed);
                    w.net.inject(packet(end, ACK, &[], &[], Sum::Wrong));
                    w.net.inject(packet(end, FIN, &[], &[], Sum::Wrong));
                    w.net.inject(packet(end, ACK, &[], &[2; 300], Sum::Wrong));
                    w.pump();
                    nic::RX_VERIFIED.store(false, Relaxed);
                    assert_eq!(info().send_used, bytes.len());
                    assert_eq!(info().recv_used, 0);
                    assert_eq!(info().state, State::Established);
                }
                1 => {
                    let middle = una.wrapping_add(3071);
                    receive(w, port, seq, middle, ACK, &[]);
                    receive(w, port, seq, middle, ACK, &[]);
                    assert_eq!(info().send_used, bytes.len() - 3071);
                    assert_eq!(counter(&cmd::run("net tcp eth0"), "ack_runs=")
                        - counter(&start, "ack_runs="), usize::from(fast));
                }
                2 => {
                    let hist = |s: &str, name: &str| -> u64 {
                        let row = s.lines().find_map(|l| l.strip_prefix(name)).unwrap();
                        let bins = row.split_whitespace().map(|n| n.parse::<u64>().unwrap());
                        bins.sum()
                    };
                    let before = cmd::run("net tcp eth0 timing=on");
                    for i in 1..=16 {
                        w.net.inject(packet(una.wrapping_add(365 * i), ACK, &[], &[], Sum::Right));
                    }
                    w.pump();
                    let after = cmd::run("net tcp eth0 timing=off");
                    for name in ["enter_us ", "done_us ", "upper_us "] {
                        assert_eq!(hist(&after, name) - hist(&before, name), 16);
                    }
                }
                269 => {
                    let block = frames::sack(&[(una.wrapping_add(1460), una.wrapping_add(2920))]);
                    w.net.inject(packet(una, ACK, &block, &[], Sum::Right));
                    w.pump();
                    assert_eq!(info().sacked, 1460);
                }
                _ => {}
            }
            if round != 2 { receive(w, port, seq, end, ACK, &[]); }
            let s = info();
            assert_eq!((s.send_used, s.in_flight, s.sacked, s.lost), (0, 0, 0, 0));
            states.push((s.cwnd, s.recovery, s.retransmit_at, s.rto_ms));
            una = end;
        }
        let status = cmd::run("net tcp eth0");
        let delta = |name| counter(&status, name) - counter(&start, name);
        assert_eq!(delta("ack_grouped="), if batch { 16 } else { 0 });
        if fast { assert!(delta("ack_records=") >= 1024); }
        else { assert_eq!(delta("ack_records="), 0); }
        for key in ["bad_ack=", "bad_data=", "bad_control=", "hw_checked=", "hw_mismatch="] {
            assert_eq!(delta(key), 1, "{key}");
        }
        assert_eq!(delta("tcp_bad_sum="), 3);
        if let Some(expected) = &baseline {
            for (i, (a, b)) in states.iter().zip(expected).enumerate() {
                assert_eq!(a, b, "case {case} round {i}");
            }
        }
        else { baseline = Some(states); }
        TCP.abort(conn);
        TCP.close(listener);
        w.run_for(SEC);
    }
    for option in ["fast", "batch", "verify"] {
        cmd::run(&format!("net tcp eth0 {option}=off"));
    }
    cmd::run("net gro eth0 off");
}

// Vary ownership order, ring wrap, the first unacknowledged byte
// and the mode at replay. Only a new bulk window can reserve frames.
fn saved_groups(w: &mut World<Client>, dev: net::Nic) {
    use crate::machine::cmd;
    use std::sync::atomic::Ordering::Relaxed;
    let counter = |text: &str, name: &str| -> usize {
        text.split_whitespace().find_map(|p| p.strip_prefix(name)).unwrap().parse().unwrap()
    };
    nic::TCP_OFFLOAD.store(true, Relaxed);
    nic::TCP_BULK.store(8, Relaxed);
    let listener = TCP.listen_with(&dev, PORT, 1, net::tcp::Buffers::Bulk).unwrap();
    let mut cases = 0;
    for (mode, offset) in [
        ("share", 0), ("share", 3071), ("share", 4871), ("group", 3071), ("copy", 3071),
        ("reuse", 0), ("reuse", 3071), ("reuse", 4871),
    ] {
        let start = cmd::run(&format!("net tcp eth0 save={mode}"));
        assert_eq!(counter(&start, "save_reserved_global="), 0);
        let share = matches!(mode, "share" | "reuse");
        let port = 32600 + cases;
        cases += 1;
        let mut una = syn(w, port, 72);
        receive(w, port, 72, una, ACK, &[]);
        let conn = TCP.accept(listener, 1).unwrap();
        let data: Vec<_> = (0..4981u32).map(|i| (i ^ (i >> 8)) as u8).collect();
        w.pump(); // Drain the window update sent by accept.
        // Keep the entire first request pending until TCP has retired
        // its references, then let the driver read the same bytes.
        nic::stall(0, true);
        assert_eq!(TCP.send(conn, &data, 100), data.len() as isize);
        let before = w.net.sent.len();
        una = una.wrapping_add(data.len() as u32);
        receive(w, port, 72, una, ACK, &[]);
        assert_eq!(TCP.snapshot(TCP.slot_index(conn).unwrap()).unwrap().send_used, 0);
        nic::stall(0, false);
        w.pump();
        for (i, part) in data.chunks(1460).enumerate() {
            assert_eq!(&w.net.sent[before + i][54..], part);
        }
        // Put the next request across the 512 KiB ring boundary.
        for _ in 1..105 {
            assert_eq!(TCP.send(conn, &data, 100), data.len() as isize);
            w.pump();
            una = una.wrapping_add(data.len() as u32);
            receive(w, port, 72, una, ACK, &[]);
        }
        assert_eq!(TCP.send(conn, &data, 100), data.len() as isize);
        w.pump();
        let switched = cmd::run("net tcp eth0 save=copy");
        let delta = |name| counter(&switched, name) - counter(&start, name);
        assert_eq!(delta("save_shared_bytes="), if share { 106 * data.len() } else { 0 });
        assert_eq!(delta("save_group_bytes="), if mode == "group" { 106 * data.len() } else { 0 });
        assert_eq!(delta("save_reused="), if mode == "reuse" { 105 * 4 } else { 0 });
        // With sharing disabled the next bytes come from the ring.
        let tail = [0xA7; 1460];
        assert_eq!(TCP.send(conn, &tail, 100), tail.len() as isize);
        w.pump();
        let missing = una.wrapping_add(offset as u32);
        if offset != 0 { receive(w, port, 72, missing, ACK, &[]); }
        let next = w.net.sent.len();
        w.run_for(3 * SEC);
        let retry = w.net.sent.iter().skip(next).find(|b| b.len() > 54 && netwire::be32(b, 38) == missing)
            .expect("no retransmission after SQ completion");
        let expected = [&data[..], &tail[..]].concat();
        assert_eq!(&retry[54..], &expected[offset..offset + retry.len() - 54]);
        let replay = cmd::run("net tcp eth0");
        assert_eq!(counter(&replay, "save_replay_bytes=") > counter(&start, "save_replay_bytes="), share);
        TCP.abort(conn);
        w.run_for(SEC);
    }
    // A second connection falls back while the first holds the entire
    // simulated pool budget. Closing both must return the reservation.
    cmd::run("net tcp eth0 save=share");
    let mut conns = Vec::new();
    for port in 32700..32702 {
        let ack = syn(w, port, 123);
        receive(w, port, 123, ack, ACK, &[]);
        let conn = TCP.accept(listener, 1).unwrap();
        conns.push(conn);
        let before = cmd::run("net tcp eth0");
        assert_eq!(counter(&before, "save_reserved_global="), crate::machine::POOL_FRAMES / 8);
        assert_eq!(TCP.send(conn, &[7; 4981], 100), 4981);
        w.pump();
        let key = if port == 32700 { "save_shared_bytes=" } else { "save_fallback_bytes=" };
        assert_eq!(counter(&cmd::run("net tcp eth0"), key) - counter(&before, key), 4981);
    }
    for conn in conns { TCP.abort(conn); }
    TCP.close(listener);
    w.run_for(SEC);
    assert_eq!(counter(&cmd::run("net tcp eth0 save=copy"), "save_reserved_global="), 0);
    nic::TCP_BULK.store(0, Relaxed);
    nic::TCP_OFFLOAD.store(false, Relaxed);
}

// One application write crosses the eight-frame cut. While the
// driver is stalled the second batch must stay behind the first one.
fn send_lanes(w: &mut World<Client>, dev: net::Nic) {
    use crate::machine::cmd;
    use std::sync::atomic::Ordering::Relaxed;
    let counter = |text: &str, name: &str| -> usize {
        text.split_whitespace().find_map(|p| p.strip_prefix(name)).unwrap().parse().unwrap()
    };
    cmd::run("tcpstat tx=on");
    cmd::run("net tcp eth0 save=reuse");
    nic::TCP_BULK.store(8, Relaxed);
    nic::TCP_OFFLOAD.store(true, Relaxed);
    let listener = TCP.listen_with(&dev, PORT, 1, net::tcp::Buffers::Bulk).unwrap();
    let data: Vec<_> = (0..16384u32).map(|p| (p ^ (p >> 9)) as u8).collect();
    for (index, (mode, limit)) in [("move", 16), ("early", 8), ("early", 32)].into_iter().enumerate() {
        let port = 32800 + index as u16;
        let mut una = syn(w, port, 452);
        receive(w, port, 452, una, ACK, &[]);
        let conn = TCP.accept(listener, 1).unwrap();
        w.pump();
        // Open cwnd beyond the test write.
        for _ in 0..4 {
            assert_eq!(TCP.send(conn, &data[..1460], 100), 1460);
            w.pump();
            una = una.wrapping_add(1460);
            receive(w, port, 452, una, ACK, &[]);
        }
        let status = cmd::run(&format!("net tx eth0 limit={limit}"));
        assert!(status.contains(&format!("limit={limit} ")));
        let start = cmd::run(&format!("net tx eth0 unlock={mode}"));
        let before = w.net.sent.len();
        nic::stall(0, true);
        assert_eq!(TCP.send(conn, &data, 100), data.len() as isize);
        let full = cmd::run("net tx eth0 unlock=off");
        assert!(full.contains("q0_depth=12 "), "{full}");
        let delta = |k| counter(&full, k) - counter(&start, k);
        assert_eq!(delta("fallback="), usize::from(limit == 8));
        assert_eq!(delta("early="), usize::from(mode == "early"));
        assert_eq!(delta("moved="), usize::from(mode == "move"));
        nic::stall(0, false);
        w.pump();
        for (i, part) in data.chunks(1460).enumerate() {
            let frame = &w.net.sent[before + i];
            assert_eq!(netwire::be32(frame, 38), una.wrapping_add((1460 * i) as u32));
            assert_eq!(&frame[54..], part);
        }
        receive(w, port, 452, una.wrapping_add(data.len() as u32), ACK, &[]);
        assert_eq!(TCP.snapshot(TCP.slot_index(conn).unwrap()).unwrap().send_used, 0);
        TCP.abort(conn);
        w.run_for(SEC);
    }
    TCP.close(listener);
    w.run_for(SEC);
    cmd::run("net tcp eth0 save=copy");
    nic::TCP_BULK.store(0, Relaxed);
    nic::TCP_OFFLOAD.store(false, Relaxed);
    let status = cmd::run("tcpstat tx=off");
    assert!(status.contains("acklock_work_ns=") && status.contains("window_calls="));
}

fn bulk_groups(w: &mut World<Client>, dev: net::Nic) {
    // With packet tracing, preserve one ordinary frame per trace event.
    crate::machine::ffi::tp_set_all(true);
    // A stalled lane at half capacity triggers bounded waiting. Keep the
    // new data queued across a change to the checksum setting.
    // The WQE still needs the checksum that the stack promised.
    {
        use std::sync::atomic::Ordering;
        let listener = TCP.listen(&dev, PORT).unwrap();
        let ack = syn(w, 31888, 123);
        receive(w, 31888, 123, ack, ACK, &[]);
        let conn = TCP.accept(listener, 1).unwrap();
        let before = nic::COMPLETED.load(Ordering::Relaxed);
        nic::TCP_BULK.store(8, Ordering::Relaxed);
        let pairs = nic::ADJACENT.load(Ordering::Relaxed);
        let status = crate::machine::cmd::run("net tx eth0 wait=on");
        assert!(status.contains("wait=1 capacity=256"), "{status}");
        nic::stall(0, true);
        let mut queued = net::FrameQueue::new();
        let reply = w.net.sent.last().unwrap();
        for _ in 0..128 {
            let mut f = net::Frame::alloc_tx(reply.len()).unwrap();
            assert!(f.fill(reply));
            queued.push(f);
        }
        assert_eq!(dev.submit_tx(queued), 128);
        nic::TCP_OFFLOAD.store(true, Ordering::Relaxed);
        let app = crate::world::App::spawn("tcp/blocked", 1, move || TCP.send(conn, &[7; 4980], 100));
        w.run_for(SEC / 100);
        assert_eq!(app.take(), Some(4980));
        let status = crate::machine::cmd::run("net tx eth0 wait=off");
        assert!(status.contains("q0_depth=132 ") && status.contains("q0_wait=3 q0_exhausted=1"), "{status}");
        nic::TCP_OFFLOAD.store(false, Ordering::Relaxed);
        nic::stall(0, false);
        w.pump();
        assert_eq!(nic::COMPLETED.load(Ordering::Relaxed), before + 4);
        assert_eq!(nic::ADJACENT.load(Ordering::Relaxed), pairs + 3);
        TCP.abort(conn);
        TCP.close(listener);
        w.run_for(SEC);
    }
    crate::machine::ffi::tp_set_all(false);
    // Queue four segments with one header. Disable both switches before
    // draining, ACK into the middle of segment three, then require a
    // plain retransmission from that exact byte of the retained copy.
    {
        use std::sync::atomic::Ordering::Relaxed;
        let listener = TCP.listen(&dev, PORT).unwrap();
        let ack = syn(w, 31889, 123);
        receive(w, 31889, 123, ack, ACK, &[]);
        let conn = TCP.accept(listener, 1).unwrap();
        let data: Vec<_> = (0..4981u32).map(|i| (i ^ (i >> 8)) as u8).collect();
        let before = w.net.sent.len();
        nic::stall(0, true);
        nic::TCP_BULK.store(8, Relaxed);
        nic::TCP_OFFLOAD.store(true, Relaxed);
        assert_eq!(TCP.send(conn, &data, 100), data.len() as isize);
        nic::TCP_OFFLOAD.store(false, Relaxed);
        nic::TCP_BULK.store(0, Relaxed);
        nic::stall(0, false);
        w.pump();
        assert_eq!(nic::GROUPS.load(Relaxed), 1);
        for (i, part) in data.chunks(1460).enumerate() {
            let frame = &w.net.sent[before + i];
            assert_eq!(netwire::be32(frame, 38), ack.wrapping_add((i * 1460) as u32));
            assert_eq!(&frame[54..], part);
        }
        let offset = 3071;
        let missing = ack.wrapping_add(offset as u32);
        receive(w, 31889, 123, missing, ACK, &[]);
        let next = w.net.sent.len();
        w.run_for(3 * SEC);
        let retry = w.net.sent.iter().skip(next).find(|b| b.len() > 54 && netwire::be32(b, 38) == missing)
            .expect("partial ACK did not retransmit the first missing byte");
        assert_eq!(&retry[54..], &data[offset..offset + retry.len() - 54]);
        assert_eq!(nic::GROUPS.load(Relaxed), 1);
        TCP.abort(conn);
        TCP.close(listener);
        w.run_for(SEC);
    }
    // With just two free slots, a four-packet request is rejected
    // intact. A payload must never escape as a separate Ethernet frame.
    {
        use std::sync::atomic::Ordering::Relaxed;
        let listener = TCP.listen(&dev, PORT).unwrap();
        let ack = syn(w, 31890, 123);
        receive(w, 31890, 123, ack, ACK, &[]);
        let conn = TCP.accept(listener, 1).unwrap();
        nic::stall(0, true);
        let mut queued = net::FrameQueue::new();
        let reply = w.net.sent.last().unwrap();
        for _ in 0..254 {
            let mut frame = net::Frame::alloc_tx(reply.len()).unwrap();
            assert!(frame.fill(reply));
            queued.push(frame);
        }
        assert_eq!(dev.submit_tx(queued), 254);
        crate::machine::cmd::run("net tx eth0 unlock=early");
        nic::TCP_BULK.store(8, Relaxed);
        nic::TCP_OFFLOAD.store(true, Relaxed);
        assert_eq!(TCP.send(conn, &[7; 4981], 100), 4981);
        let status = crate::machine::cmd::run("net tx eth0");
        assert!(status.contains("q0_depth=254 ") && status.contains("q0_drop=4 "), "{status}");
        assert!(status.contains("fallback=1"), "{status}");
        crate::machine::cmd::run("net tx eth0 unlock=off");
        nic::TCP_OFFLOAD.store(false, Relaxed);
        nic::TCP_BULK.store(0, Relaxed);
        nic::stall(0, false);
        w.pump();
        assert_eq!(nic::GROUPS.load(Relaxed), 1);
        TCP.abort(conn);
        TCP.close(listener);
        w.run_for(SEC);
    }
    // Keep nine connections open. Eight fit in the node reserve, the
    // ninth uses the ordinary heap. Deliver the group's packets in one
    // harvest, including across sequence wrap and the end of the ring.
    let listener = TCP.listen_with(&dev, PORT, 1, net::tcp::Buffers::Bulk).unwrap();
    let mut connections = Vec::new();
    for pass in 0..2 {
        for i in 0..9 {
            let port = 31000 + pass * 10 + i;
            let mut seq = u32::MAX - 1279;
            let ack = syn(w, port, seq);
            receive(w, port, seq, ack, ACK, &[]);
            let conn = TCP.accept(listener, 1).unwrap();
            assert_eq!(TCP.snapshot(TCP.slot_index(conn).unwrap()).unwrap().recv_size, 512 * 1024);
            connections.push(conn);
            w.pump();
            for run in 0..if i == 0 { 53 } else { 2 } {
                let mut expected = Vec::new();
                let sent = w.net.sent.len();
                for j in 0..8 {
                    let data = [u8::try_from((run + j + pass + i) % 256).unwrap(); 1301];
                    let packet = frames::tcp(IP, ETH0_IP, port, PORT, seq, ack, ACK, u16::MAX,
                        &[], &data, Sum::Right);
                    w.net.inject(frames::ipv4(ETH0_MAC, MAC, &Ip::new(IP, ETH0_IP, IP_PROTO_TCP), &packet));
                    expected.extend_from_slice(&data);
                    seq = seq.wrapping_add(data.len() as u32);
                }
                w.pump();
                let replies = &w.net.sent[sent..];
                assert_eq!(replies.len(), 4, "one ACK per pair");
                assert_eq!(seg::ack(ipv4_parts(replies.last().unwrap()).unwrap().l4), seq);
                let mut got = vec![0; expected.len()];
                let mut at = 0;
                while at < got.len() {
                    let n = TCP.recv(conn, &mut got[at..], 1);
                    assert!(n > 0);
                    at += n as usize;
                }
                assert_eq!(got, expected);
            }
            // Fill a gap, then two consecutive packets. Every one
            // should be acknowledged while recovering from the hole.
            let sent = w.net.sent.len();
            for off in [1u32, 0, 2, 3] {
                let packet = frames::tcp(IP, ETH0_IP, port, PORT, seq.wrapping_add(off), ack, ACK,
                    u16::MAX, &[], &[off as u8], Sum::Right);
                w.net.inject(frames::ipv4(ETH0_MAC, MAC, &Ip::new(IP, ETH0_IP, IP_PROTO_TCP), &packet));
            }
            w.pump();
            assert_eq!(w.net.sent.len() - sent, 4);
            let mut in_order = [0; 4];
            assert_eq!(TCP.recv(conn, &mut in_order, 1), 4);
            assert_eq!(in_order, [0, 1, 2, 3]);
            seq = seq.wrapping_add(4);
            // A bad checksum must not swallow the preceding ACK or leak
            // corrupt bytes. The next valid FIN still closes the stream.
            let sent = w.net.sent.len();
            for (off, flags, data, sum) in [(0, ACK, b'a', Sum::Right),
                (1, ACK, b'x', Sum::Wrong), (1, FIN, b'b', Sum::Right)] {
                let packet = frames::tcp(IP, ETH0_IP, port, PORT, seq.wrapping_add(off), ack, flags,
                    u16::MAX, &[], &[data], sum);
                w.net.inject(frames::ipv4(ETH0_MAC, MAC, &Ip::new(IP, ETH0_IP, IP_PROTO_TCP), &packet));
            }
            w.pump();
            assert_eq!(w.net.sent.len() - sent, 2);
            let mut got = [0; 2];
            assert_eq!(TCP.recv(conn, &mut got, 1), 2);
            assert_eq!(&got, b"ab");
            assert_eq!(TCP.recv(conn, &mut got, 1), 0);
        }
        for conn in connections.drain(..) {
            TCP.abort(conn);
        }
        w.run_for(SEC);
    }
    TCP.close(listener);
    w.run_for(SEC);
}


/// Validate stream contents and the ACK sequence independently of GRO
/// statistics. None of these receives can wait for a future harvest.
fn gro_groups(w: &mut World<Client>, dev: net::Nic) {
    use crate::machine::cmd;
    assert!(cmd::run("net gro eth0").contains("gro_view=0"));
    dev.tune_tcp_queues(true, true).unwrap();
    let on = cmd::run("net gro eth0");
    assert!(on.contains("gro=2 ") && on.contains("gro_view=0") && on.contains("gro_gather=1"));
    assert!(on.contains("gro_recycle=1") && cmd::run("net tx eth0").contains("balance=1"));
    assert!(cmd::run("net tcp eth0").contains("ack_batch=1"));
    dev.tune_tcp_queues(false, false).unwrap();
    assert!(cmd::run("net gro eth0").contains("gro=0 "));
    assert!(cmd::run("net tcp eth0").contains("ack_batch=0"));
    assert!(cmd::run("net tx eth0").contains("balance=0"));
    assert!(cmd::run("net gro eth0 view=on").contains("gro_view=1"));
    assert!(cmd::run("net gro eth0").contains("gro_recycle=0 rx_saved=0"));
    assert!(cmd::run("net gro eth0 recycle=on").contains("gro_recycle=1"));
    assert!(cmd::run("net gro eth0 recycle=maybe").contains("usage:"));
    let port = 31971;
    let mut seq = u32::MAX - 513;
    let listener = TCP.listen_with(&dev, PORT, 1, net::tcp::Buffers::Bulk).unwrap();
    let ack = syn(w, port, seq);
    receive(w, port, seq, ack, ACK, &[]);
    let conn = TCP.accept(listener, 1).unwrap();
    w.pump();

    let inject = |w: &mut World<Client>, at, data: &[u8], window, sum| {
        let bytes = frames::tcp(IP, ETH0_IP, port, PORT, at, ack, ACK | seg::PSH, window, &[], data, sum);
        w.net.inject(frames::ipv4(ETH0_MAC, MAC, &Ip::new(IP, ETH0_IP, IP_PROTO_TCP), &bytes));
    };
    let read = |expected: &[u8]| {
        let mut got = vec![0; expected.len()];
        let mut at = 0;
        while at < got.len() {
            let n = TCP.recv(conn, &mut got[at..], 1);
            assert!(n > 0);
            at += n as usize;
        }
        assert_eq!(got, expected);
    };
    assert!(cmd::run("net gro eth0").contains("gro=0 "));
    assert!(cmd::run("net gro eth0 65").contains("usage:"));
    for (mode, count, size, interval) in [
        ("pair", 17, 1301, 2), ("8", 19, 1460, 8), ("16", 33, 1000, 16),
        ("32", 64, 1000, 32), ("64", 64, 1000, 64),
    ] {
        let status = cmd::run(&format!("net gro eth0 {mode}"));
        assert!(status.contains(&format!("gro={interval} ")), "{status}");
        let mut wanted = Vec::new();
        let mut acks = Vec::new();
        let before = w.net.sent.len();
        for i in 0..count {
            let data = vec![i as u8; size];
            inject(w, seq, &data, 65535, Sum::Right);
            wanted.extend_from_slice(&data);
            seq = seq.wrapping_add(size as u32);
            if (i + 1) % interval == 0 || i + 1 == count { acks.push(seq); }
        }
        w.pump();
        let sent: Vec<_> = w.net.sent[before..].iter().map(|b| seg::ack(ipv4_parts(b).unwrap().l4)).collect();
        assert_eq!(sent, acks, "mode {mode}");
        read(&wanted);
    }

    // A 64-frame harvest of full segments crosses the IPv4 size
    // limit, and later the receive ring wraps. Each needs two ACKs.
    for _ in 0..6 {
        let before = w.net.sent.len();
        let mut wanted = Vec::new();
        for i in 0..64 {
            let data = [i; 1460];
            inject(w, seq, &data, 65535, Sum::Right);
            wanted.extend_from_slice(&data);
            seq = seq.wrapping_add(1460);
        }
        w.pump();
        assert_eq!(w.net.sent.len() - before, 2);
        assert_eq!(seg::ack(ipv4_parts(w.net.sent.last().unwrap()).unwrap().l4), seq);
        read(&wanted);
    }
    let status = cmd::run("net gro eth0");
    assert!(status.contains("gro_max=64240"), "{status}");

    assert!(!status.contains("view_bytes=0 "), "{status}");
    assert!(status.contains("rx_saved=64 "), "{status}");
    assert!(!status.contains("rx_reused=0 "), "{status}");
    assert!(status.contains("view_live_global=0"), "{status}");

    // Pin the allowed eighth of the machine's 512 frames. The copied
    // suffix and new views must stay ordered across short application reads.
    let mut expected = Vec::new();
    for i in 0..72u8 {
        let data = [i; 83];
        inject(w, seq, &data, 65535, Sum::Right);
        seq = seq.wrapping_add(83);
        expected.extend_from_slice(&data);
        if i == 63 || i == 71 { w.pump(); }
        if i == 63 {
            // All 64 frames are loaned. No buffer is available for DMA.
            let status = cmd::run("net gro eth0");
            assert!(status.contains("view_live_global=64") && status.contains("rx_saved=0 "), "{status}");
        }
    }
    let status = cmd::run("net gro eth0");
    assert!(status.contains("view_live_global=64"), "{status}");
    let mut head = [0; 93];
    assert_eq!(TCP.recv(conn, &mut head, 1), 93);
    assert_eq!(head, &expected[..93]);
    assert!(cmd::run("net gro eth0 view=off").contains("view_live_global=63"));
    // Dropping spare capacity must leave a partly consumed frame and
    // all subsequent views intact. Toggle the cache with readers live.
    let status = cmd::run("net gro eth0 recycle=off");
    assert!(status.contains("gro_recycle=0 rx_saved=0 ") && status.contains("view_live_global=63"));
    assert!(cmd::run("net gro eth0 recycle=on").contains("gro_recycle=1"));
    // A gathered suffix between two frame-backed ranges must not
    // disturb the unread tail of the first frame.
    assert!(cmd::run("net gro eth0 gather=on").contains("gro_gather=1"));
    let counter = |status: &str, name: &str| -> u64 {
        status.split_whitespace().find_map(|s| s.strip_prefix(name)).unwrap().parse().unwrap()
    };
    let before_views = counter(&status, "view_bytes=");
    for enabled in [false, true] {
        if enabled { cmd::run("net gro eth0 view=on"); }
        for data in [b"left", b"tail"] {
            inject(w, seq, data, 65535, Sum::Right);
            expected.extend_from_slice(data);
            seq = seq.wrapping_add(4);
        }
        w.pump();
    }
    let saved = cmd::run("net gro eth0 gather=off");
    assert!(saved.contains("gather_bytes=8 "), "{saved}");
    // Only one credit was free for the last two-frame run. The first
    // packet uses it and the second must fall back to a normal copy.
    assert_eq!(counter(&saved, "view_live_global="), 64);
    assert_eq!(counter(&saved, "view_bytes=") - before_views, 4);
    // One partial frame and ten whole frames fit. The trailing byte
    // belongs to the next view and cannot release it yet.
    let stop = 12 * 83 + 1;
    let mut group = vec![0; stop - 93];
    assert_eq!(TCP.recv(conn, &mut group, 1), group.len() as isize);
    assert_eq!(group, &expected[93..stop]);
    assert_eq!(counter(&cmd::run("net gro eth0"), "view_live_global="), 53);
    for bytes in expected[stop..].chunks(313) { read(bytes); }
    assert!(cmd::run("net gro eth0").contains("view_live_global=0"));

    // A changed window and a checksum failure each end a run. Reuse
    // the missing sequence number with the right byte.
    let before = w.net.sent.len();
    for (i, data, window, sum) in [(0, b'a', 50, Sum::Right), (1, b'b', 50, Sum::Right),
        (2, b'c', 51, Sum::Right), (3, b'd', 51, Sum::Right), (4, b'x', 51, Sum::Wrong),
        (4, b'e', 51, Sum::Right), (5, b'f', 51, Sum::Right)]
    {
        inject(w, seq.wrapping_add(i), &[data], window, sum);
    }
    w.pump();
    let ends: Vec<_> = w.net.sent[before..].iter()
        .map(|b| seg::ack(ipv4_parts(b).unwrap().l4).wrapping_sub(seq)).collect();
    assert_eq!(ends, [2, 4, 6]);
    read(b"abcdef");
    seq = seq.wrapping_add(6);

    // Do not merge over a gap, duplicate or pending FIN.
    let before = w.net.sent.len();
    for i in [0, 1, 3, 3, 2, 4, 5] {
        inject(w, seq.wrapping_add(i), &[i as u8], 51, Sum::Right);
    }
    w.pump();
    let ends: Vec<_> = w.net.sent[before..].iter()
        .map(|b| seg::ack(ipv4_parts(b).unwrap().l4).wrapping_sub(seq)).collect();
    assert_eq!(ends, [2, 2, 2, 4, 5, 6]);
    read(&[0, 1, 2, 3, 4, 5]);
    seq = seq.wrapping_add(6);
    receive(w, port, seq.wrapping_add(2), ack, FIN, &[]);
    inject(w, seq, b"a", 51, Sum::Right);
    inject(w, seq.wrapping_add(1), b"b", 51, Sum::Right);
    w.pump();
    read(b"ab");
    assert_eq!(state(conn), State::CloseWait);
    TCP.abort(conn);
    TCP.close(listener);
    w.run_for(SEC);
    cmd::run("net gro eth0 view=off");
    cmd::run("net gro eth0 gather=on");
    // Fill an ordinary unscaled window exactly and send beyond it.
    // The byte at the right edge cannot enter the stream until the
    // application reads, advertises new credit and the peer retries.
    let listener = TCP.listen(&dev, PORT).unwrap();
    let start = 1234;
    let ack = syn(w, port, start);
    receive(w, port, start, ack, ACK, &[]);
    let conn = TCP.accept(listener, 1).unwrap();
    w.pump();
    let before = w.net.sent.len();
    let credit = TCP.snapshot(TCP.slot_index(conn).unwrap()).unwrap().recv_size;
    assert_eq!(credit, 8192);
    for i in 0..9 {
        let bytes = frames::tcp(IP, ETH0_IP, port, PORT, start + i * 1024, ack, ACK, 65535,
            &[], &[7; 1024], Sum::Right);
        w.net.inject(frames::ipv4(ETH0_MAC, MAC, &Ip::new(IP, ETH0_IP, IP_PROTO_TCP), &bytes));
    }
    w.pump();
    let edge = start + credit as u32;
    let first = ipv4_parts(&w.net.sent[before]).unwrap().l4;
    assert_eq!((seg::ack(first), seg::window(first)), (edge, 0));
    let mut buffer = vec![0; credit+1];
    assert_eq!(TCP.recv(conn, &mut buffer, 1), credit as isize);
    assert!(buffer[..credit].iter().all(|&b| b == 7));
    receive(w, port, edge, ack, ACK, b"z");
    assert_eq!(TCP.recv(conn, &mut buffer, 1), 1);
    assert_eq!(buffer[0], b'z');
    TCP.abort(conn);
    TCP.close(listener);
    w.run_for(SEC);
    assert!(cmd::run("net gro eth0 off").contains("gro=0 "));
    assert!(cmd::run("net gro eth0 view=off").contains("gro_view=0"));
    assert!(cmd::run("net gro eth0 gather=off").contains("gather_bytes=8 "));
    assert!(cmd::run("net gro eth0 recycle=off").contains("rx_saved=0 "));
}

/// Identical data and ACK/window tuples for per-segment, gathered
/// and heap copies. Count actual part acquisitions independently.
fn gathered_windows(w: &mut World<Client>, dev: net::Nic, kib: usize) {
    use crate::machine::cmd;
    let counter = |text: &str, name: &str| -> usize {
        text.split_whitespace().find_map(|p| p.strip_prefix(name)).unwrap().parse().unwrap()
    };
    let mut baseline = None;
    for (case, local, gather) in [(0, true, false), (1, true, true), (2, false, true)] {
        if kib > 512 && !local { continue; }
        let status = cmd::run(&format!("net tcp eth0 window={kib}"));
        assert_eq!(counter(&status, "window_kib="), kib);
        cmd::run(if local { "tcpstat local=on" } else { "tcpstat local=off" });
        let status = cmd::run(if gather { "net gro eth0 gather=on" } else { "net gro eth0 gather=off" });
        let port = 31980 + case;
        let mut seq = u32::MAX - 55;
        let listener = TCP.listen_with(&dev, PORT, 1, net::tcp::Buffers::Bulk).unwrap();
        // Scale the window so each ACK can advertise the space left
        // after its own prefix, including with a 2 MiB receive ring.
        let mut opts = frames::mss(1460);
        opts.extend(frames::ws(0));
        let request = frames::tcp(IP, ETH0_IP, port, PORT, seq - 1, 0, seg::SYN, 65535, &opts, &[], Sum::Right);
        w.net.inject(frames::ipv4(ETH0_MAC, MAC, &Ip::new(IP, ETH0_IP, IP_PROTO_TCP), &request));
        w.pump();
        let reply = ipv4_parts(w.net.sent.last().unwrap()).unwrap().l4;
        assert_eq!(seg::flags(reply), seg::SYN | ACK);
        let ack = seg::seq(reply).wrapping_add(1);
        receive(w, port, seq, ack, ACK, &[]);
        let conn = TCP.accept(listener, 1).unwrap();
        w.pump();

        let shift = (kib / 512).trailing_zeros() as u8 + 4;
        let info = TCP.snapshot(TCP.slot_index(conn).unwrap()).unwrap();
        assert_eq!(info.recv_size, kib * 1024);
        assert_eq!(info.scales, Some((shift, 0)));
        // A live ring and its negotiated scale must stay fixed.
        cmd::run("net tcp eth0 window=512");
        let mut replies = Vec::new();
        let mut total = 0usize;
        let mut locks = 0usize;
        let mut packets = 0;
        let mut largest = counter(&status, "gro_max=");
        let part = 16 * 1024;
        for round in 0..18 * (kib / 512) {
            // The first group ends exactly on a part boundary. Later
            // ones split segments across parts, leases and ring wrap.
            let intervals = [("pair", 2), ("8", 8), ("16", 16), ("32", 32), ("64", 64)];
            let (mode, interval) = intervals[round % intervals.len()];
            cmd::run(&format!("net gro eth0 {mode}"));
            let count = match round {
                0 => 16,
                1 => 8, 2 => 17, 3 => 31, 4 => 41,
                6 => 24, 7 => 32, 8 => 33,
                _ => 41,
            };
            packets += count;
            let before = w.net.sent.len();
            let mut wanted = Vec::new();
            let mut ends = Vec::new();
            for i in 0..count {
                let size = if round == 0 { 1024 } else { 1177 + (59*i + round) % 270 };
                let bytes: Vec<u8> = (0..size).map(|j| ((total + wanted.len() + j) ^ i) as u8).collect();
                let seg = frames::tcp(IP, ETH0_IP, port, PORT, seq, ack, ACK, 65535, &[], &bytes, Sum::Right);
                w.net.inject(frames::ipv4(ETH0_MAC, MAC, &Ip::new(IP, ETH0_IP, IP_PROTO_TCP), &seg));
                if local && !gather { locks += ((total + wanted.len()) % part + size).div_ceil(part); }
                wanted.extend_from_slice(&bytes);
                seq = seq.wrapping_add(size as u32);
                if (i + 1) % interval == 0 || i + 1 == count { ends.push(seq); }
            }
            largest = largest.max(wanted.len());
            if local && gather { locks += (total % part + wanted.len()).div_ceil(part); }
            total += wanted.len();
            w.pump();
            let sent = &w.net.sent[before..];
            assert_eq!(sent.len(), ends.len());
            for (frame, end) in sent.iter().zip(ends) {
                let segment = ipv4_parts(frame).unwrap().l4;
                assert_eq!(seg::ack(segment), end);
                replies.push((end, seg::window(segment)));
            }
            let mut got = vec![0; wanted.len()];
            let mut offset = 0;
            while offset < got.len() {
                let n = TCP.recv(conn, &mut got[offset..], 1);
                assert!(n > 0);
                offset += n as usize;
            }
            assert_eq!(got, wanted);
        }
        let after = cmd::run("net gro eth0");
        for (name, expected) in [("gro_runs=", 18 * (kib / 512)), ("gro_segments=", packets),
                                 ("gro_bytes=", total), ("gro_acks=", replies.len()), ("gro_write_locks=", locks)] {
            assert_eq!(counter(&after, name) - counter(&status, name), expected, "{name}");
        }
        assert_eq!(counter(&after, "gro_max="), largest);
        assert_eq!(counter(&after, "gather_bytes=") - counter(&status, "gather_bytes="),
                   if local && gather { total } else { 0 });
        assert!(replies[0].1 > replies[1].1);
        assert!(total > kib * 1024);
        if let Some(expected) = &baseline { assert_eq!(expected, &replies); }
        else { baseline = Some(replies); }
        TCP.abort(conn);
        TCP.close(listener);
        w.run_for(SEC);
    }
    cmd::run("tcpstat local=on");
    cmd::run("net gro eth0 off");
    cmd::run("net gro eth0 gather=off");
}

fn wide_fallback(w: &mut World<Client>, dev: net::Nic) {
    use crate::machine::cmd;
    let listener = TCP.listen_with(&dev, PORT, 1, net::tcp::Buffers::Bulk).unwrap();
    // A duplex 2 MiB connection occupies eight 512 KiB entries.
    // The simulated node has a smaller reserve than the EPYC host.
    let stats = cmd::run("tcpstat rx");
    let slots: usize = stats.split_whitespace().find_map(|s| s.strip_prefix("verified="))
        .unwrap().parse().unwrap();
    assert!(slots >= 8 && slots % 8 == 0);
    let mut connections = Vec::new();
    for pass in 0..2 {
        cmd::run("net tcp eth0 window=2048");
        for i in 0..=slots / 8 {
            let port = 32900 + pass * 4 + i as u16;
            let ack = syn(w, port, 23);
            receive(w, port, 23, ack, ACK, &[]);
            let conn = TCP.accept(listener, 1).unwrap();
            let info = TCP.snapshot(TCP.slot_index(conn).unwrap()).unwrap();
            assert_eq!(info.recv_size, if i < slots / 8 { 2048 * 1024 } else { 512 * 1024 });
            assert_eq!(info.scales, None);
            connections.push(conn);
            w.pump();
        }
        let status = cmd::run("tcpstat rx");
        assert!(status.contains(&format!("in_use={slots} ")), "{status}");
        for conn in connections.drain(..) { TCP.abort(conn); }
        w.run_for(SEC);
        assert!(cmd::run("tcpstat rx").contains("in_use=0 "));
    }
    cmd::run("net tcp eth0 window=512");
    TCP.close(listener);
    w.run_for(SEC);
}

fn mixed_groups(w: &mut World<Client>, dev: net::Nic) {
    use crate::machine::cmd;
    let listener = TCP.listen_with(&dev, PORT, 1, net::tcp::Buffers::Bulk).unwrap();
    cmd::run("net gro eth0 view=on");
    cmd::run("net gro eth0 recycle=on");
    let mut flows = Vec::new();
    for port in 31972..31975 {
        let start = u32::MAX - u32::from(port) + 31000;
        let ack = syn(w, port, start);
        receive(w, port, start, ack, ACK, &[]);
        flows.push((TCP.accept(listener, 1).unwrap(), port, start, ack));
    }
    assert!(cmd::run("net gro eth0 64").contains("gro_flows=0"));
    assert!(cmd::run("net gro eth0 flows=on").contains("gro_flows=1"));
    w.pump();

    // Exercise every possible boundary and both stream orders in a
    // harvest. The expected bytes identify both the flow and offset.
    let mut merged = 0;
    for n in 3..=64usize {
        let before = w.net.sent.len();
        let mut want = [Vec::new(), Vec::new(), Vec::new()];
        for i in 0..n {
            let which = (i + n) % 2;
            let (_, port, seq, ack) = &mut flows[which];
            let data = [which as u8, i as u8, n as u8, (*seq >> 8) as u8];
            let b = frames::tcp(IP, ETH0_IP, *port, PORT, *seq, *ack, ACK, 65535, &[], &data, Sum::Right);
            w.net.inject(frames::ipv4(ETH0_MAC, MAC, &Ip::new(IP, ETH0_IP, IP_PROTO_TCP), &b));
            want[which].extend_from_slice(&data);
            *seq = seq.wrapping_add(data.len() as u32);
        }
        w.pump();
        merged += 1;
        assert_eq!(w.net.sent.len() - before, 2, "harvest {n}");
        for (i, &(c, port, end, _)) in flows.iter().take(2).enumerate() {
            let mut buf = vec![0; want[i].len()];
            let mut off = 0;
            while off < buf.len() {
                let n = TCP.recv(c, &mut buf[off..], 1);
                assert!(n > 0);
                off += n as usize;
            }
            assert_eq!(buf, want[i]);
            assert!(w.net.sent[before..].iter().any(|frame| {
                let b = ipv4_parts(frame).unwrap().l4;
                seg::dst_port(b) == port && seg::ack(b) == end
            }));
        }
    }

    // Leave two frames unread by the first connection through abort.
    let (_, port, seq, ack) = &mut flows[0];
    for _ in 0..2 {
        let b = frames::tcp(IP, ETH0_IP, *port, PORT, *seq, *ack, ACK, 65535, &[], b"queued", Sum::Right);
        w.net.inject(frames::ipv4(ETH0_MAC, MAC, &Ip::new(IP, ETH0_IP, IP_PROTO_TCP), &b));
        *seq = seq.wrapping_add(6);
    }
    w.pump();

    // Reject a third stream, a changed advertisement and an invalid
    // packet without moving any packet from the original schedule.
    for case in 0..3 {
        let before = w.net.sent.len();
        for (i, which) in [0, 1, 0, if case == 0 { 2 } else { 1 }].into_iter().enumerate() {
            let (_, port, seq, ack) = &mut flows[which];
            let corrupt = case == 2 && i == 3;
            let sum = if corrupt { Sum::Wrong } else { Sum::Right };
            let wnd = if case == 1 && i == 2 { 99 } else { 65535 };
            let b = frames::tcp(IP, ETH0_IP, *port, PORT, *seq, *ack, ACK, wnd, &[], &[1], sum);
            w.net.inject(frames::ipv4(ETH0_MAC, MAC, &Ip::new(IP, ETH0_IP, IP_PROTO_TCP), &b));
            if !corrupt { *seq = seq.wrapping_add(1); }
        }
        w.pump();
        assert_eq!(w.net.sent.len() - before, if case == 2 { 3 } else { 4 });
    }
    assert!(cmd::run("net gro eth0").contains(&format!("gro_mixed={merged}")));
    assert!(cmd::run("net gro eth0 flows=off").contains("gro_flows=0"));
    assert!(cmd::run("net gro eth0 off").contains("gro=0 "));
    assert!(!cmd::run("net gro eth0 view=off").contains("view_live_global=0"));
    assert!(cmd::run("net gro eth0 recycle=off").contains("rx_saved=0 "));
    for (c, ..) in flows { TCP.abort(c); }
    TCP.close(listener);
    w.run_for(SEC);
    assert!(cmd::run("net gro eth0").contains("view_live_global=0"));
}

pub fn neighbors(_: &mut Input) {
    let dev = interface();
    let mut w = World::new(Link::perfect(), Client);
    let listener = TCP.listen(&dev, PORT).unwrap();

    /* A SYN across a /31 gets a SYN-ACK in either direction. */
    let base = 0x0A00_0204;
    dev.set_mask(0xFFFF_FFFE);
    for (src, dst) in [(base, base + 1), (base + 1, base)] {
        dev.set_ip(dst);
        w.net.expect.ips = vec![dst];
        let mark = w.net.sent.len();
        let s = frames::tcp(src, dst, 30005, PORT, 999, 0, seg::SYN, u16::MAX, &[], &[], Sum::Right);
        w.net.inject(frames::ipv4(ETH0_MAC, MAC, &Ip::new(src, dst, IP_PROTO_TCP), &s));
        w.pump();
        let reply = ipv4_parts(&w.net.sent[mark]).unwrap();
        assert_eq!((reply.src, reply.dst, seg::flags(reply.l4)), (dst, src, seg::SYN | ACK));
        w.run_for(4 * SEC);
    }

    dev.set_ip(ETH0_IP);
    dev.set_mask(MASK);
    w.net.expect.ips = vec![ETH0_IP];
    let eth0 = kcore::net::Nic::find("eth0").unwrap();
    let learn = |w: &mut World<Client>, mac| {
        w.net.inject(frames::arp(ETH0_MAC, mac, netwire::ARP_OP_REPLY, mac, IP, ETH0_MAC, ETH0_IP));
        w.pump();
        assert_eq!(eth0.resolve(IP), Some(mac));
    };
    /* The SYN's address supersedes an older mapping. Learning some
     * other neighbour must not switch the connection back to it. */
    let stale = [2, 0, 0, 0, 3, 100];
    learn(&mut w, stale);
    let ack = syn(&mut w, 30006, 1000);
    receive(&mut w, 30006, 1000, ack, ACK, &[]);
    let conn = TCP.accept(listener, 1).unwrap();

    w.net.inject(frames::arp(ETH0_MAC, GW_MAC, netwire::ARP_OP_REPLY, GW_MAC, GW_IP, ETH0_MAC, ETH0_IP));
    w.pump();
    receive(&mut w, 30006, 1000, ack, ACK, b"a");
    assert_eq!(eth::dst(w.net.sent.last().unwrap()), MAC);

    /* Updates matter for both new data and data already in flight. */
    let moved = [2, 0, 0, 0, 2, 100];
    learn(&mut w, moved);
    assert_eq!(TCP.send(conn, b"hello", 100), 5);
    w.pump();
    assert_eq!(eth::dst(w.net.sent.last().unwrap()), moved);

    /* Two independent links with the very same neighbour IP. */
    let mac1 = [2, 0, 0, 0, 1, 200];
    let other = [2, 0, 0, 0, 1, 100];
    let dev1 = net::register("eth1", mac1, &nic::DRIVERS[1], (), ()).unwrap();
    dev1.set_ip(ETH0_IP + 1);
    dev1.set_mask(MASK);
    let f = frames::arp(mac1, other, netwire::ARP_OP_REPLY, other, IP, mac1, ETH0_IP + 1);
    nic::wire().inbound[1].push_back(f);
    sched::softirq_raise(kcore::softirq::TYPE_NET_RX);
    w.pump();
    let eth1 = kcore::net::Nic::find("eth1").unwrap();
    assert_eq!(eth1.resolve(IP), Some(other));
    assert_eq!(eth0.resolve(IP), Some(moved));
    learn(&mut w, MAC);
    assert_eq!(eth1.resolve(IP), Some(other));
    let mark = w.net.sent.len();
    w.run_for(2 * SEC);
    let retry = &w.net.sent[mark];
    assert_eq!(eth::dst(retry), MAC);
    let s = ipv4_parts(retry).unwrap().l4;
    assert_eq!(&s[seg::header_len(s)..], b"hello");
    w.run_for(2 * SEC);
    assert!(w.net.sent[mark..].iter().any(|f| eth::ether_type(f) == netwire::ETH_TYPE_ARP
        && netwire::arp::target_ip(&f[netwire::ETH_HDR_LEN..]) == IP));
    TCP.abort(conn);
    TCP.close(listener);
    w.run_for(SEC);
    super::audit();
}
