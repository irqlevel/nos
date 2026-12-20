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
    super::audit();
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
        nic::TCP_BULK.store(8, Relaxed);
        nic::TCP_OFFLOAD.store(true, Relaxed);
        assert_eq!(TCP.send(conn, &[7; 4981], 100), 4981);
        let status = crate::machine::cmd::run("net tx eth0");
        assert!(status.contains("q0_depth=254 ") && status.contains("q0_drop=4 "), "{status}");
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
}

fn mixed_groups(w: &mut World<Client>, dev: net::Nic) {
    use crate::machine::cmd;
    let listener = TCP.listen_with(&dev, PORT, 1, net::tcp::Buffers::Bulk).unwrap();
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
            assert_eq!(TCP.recv(c, &mut buf, 1), buf.len() as isize);
            assert_eq!(buf, want[i]);
            assert!(w.net.sent[before..].iter().any(|frame| {
                let b = ipv4_parts(frame).unwrap().l4;
                seg::dst_port(b) == port && seg::ack(b) == end
            }));
        }
    }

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
    for (c, ..) in flows { TCP.abort(c); }
    TCP.close(listener);
    w.run_for(SEC);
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
