//! Several independent transmit lanes, and one-queue compatibility.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Mutex;

use netwire::IP_PROTO_UDP;

use crate::machine::{sched, ETH0_MAC};
use crate::world::frames::{self, Ip, Sum};
use crate::world::{ETH0_IP, GW_IP, GW_MAC};
use crate::Input;

struct LaneNic;

static DRIVER: LaneNic = LaneNic;
static OUT: Mutex<[VecDeque<Vec<u8>>; 4]> = Mutex::new([const { VecDeque::new() }; 4]);
static SPREAD: AtomicBool = AtomicBool::new(true);
static STALL: AtomicBool = AtomicBool::new(false);

impl net::NetDriver for LaneNic {
    fn tx_spread(&'static self) -> Option<&'static AtomicBool> { Some(&SPREAD) }
    type Tx = usize;
    type Rx = ();

    fn flush_tx(&'static self, lane: &mut usize, queue: &mut net::TxQueue<'_>) {
        if STALL.load(Ordering::Relaxed) {
            return;
        }
        sched::harness(|| {
            let mut out = OUT.lock().unwrap_or_else(|e| e.into_inner());
            while let Some(frame) = queue.dequeue() {
                out[*lane].push_back(frame.bytes().to_vec());
                queue.done(frame);
            }
        });
    }

    fn process_rx(&'static self, _rx: &mut (), _queue: &mut net::RxQueue<'_>) {}
}

fn udp_frame(source_port: u16, destination_port: u16, marker: u8) -> net::Frame {
    let payload = frames::udp(
        ETH0_IP,
        GW_IP,
        source_port,
        destination_port,
        &[marker],
        Sum::Right,
    );
    let bytes = frames::ipv4(
        GW_MAC,
        ETH0_MAC,
        &Ip::new(ETH0_IP, GW_IP, IP_PROTO_UDP),
        &payload,
    );
    let mut frame = net::Frame::alloc_tx(bytes.len()).expect("a TX frame");
    assert!(frame.fill(&bytes));
    frame
}

fn one(frame: net::Frame) -> net::FrameQueue {
    let mut queue = net::FrameQueue::new();
    queue.push(frame);
    queue
}

fn drain(lane: usize) {
    match lane {
        0 => net::device::DEVICES.process_all_tx(),
        1 => net::device::DEVICES.process_tx_lane_1(),
        2 => net::device::DEVICES.process_tx_lane_2(),
        3 => net::device::DEVICES.process_tx_lane_3(),
        _ => unreachable!(),
    }
}

fn drain_all() {
    for lane in 0..4 {
        drain(lane);
    }
}

fn out_counts() -> [usize; 4] {
    let out = OUT.lock().unwrap_or_else(|e| e.into_inner());
    core::array::from_fn(|lane| out[lane].len())
}

// A polled NIC can have its last packet on the device when the software
// queue is empty. The first poll finds no completion, the second does.
struct PolledNic(AtomicUsize);
static POLLED: PolledNic = PolledNic(AtomicUsize::new(0));

impl net::NetDriver for PolledNic {
    type Tx = Option<net::Frame>;
    type Rx = ();

    fn flush_tx(&'static self, posted: &mut Self::Tx, queue: &mut net::TxQueue<'_>) {
        match self.0.fetch_add(1, Ordering::Relaxed) {
            0 => {
                *posted = Some(queue.dequeue().expect("a queued frame"));
                queue.request_reap();
            }
            1 => {
                assert!(queue.dequeue().is_none());
                queue.request_reap();
            }
            2 => queue.done(posted.take().expect("the frame owned by the NIC")),
            _ => panic!("a completed poll request was not cleared"),
        }
    }

    fn process_rx(&'static self, _rx: &mut (), _queue: &mut net::RxQueue<'_>) {}
}

struct NodePort(usize);
static NODES: [NodePort; 2] = [NodePort(0), NodePort(1)];
static RX_MASK: [AtomicUsize; 2] = [const { AtomicUsize::new(0) }; 2];
static REAPED: [AtomicUsize; 2] = [const { AtomicUsize::new(0) }; 2];

impl net::NetDriver for NodePort {
    type Tx = Option<net::Frame>;
    type Rx = usize;
    fn receive_node(&self) -> Option<usize> { Some(self.0) }
    fn flush_tx(&'static self, flight: &mut Self::Tx, queue: &mut net::TxQueue<'_>) {
        if let Some(frame) = flight.take() {
            REAPED[self.0].fetch_add(1, Ordering::Relaxed);
            queue.done(frame);
        }
        if let Some(frame) = queue.dequeue() {
            *flight = Some(frame);
            queue.request_reap();
        }
    }
    fn process_rx(&'static self, lane: &mut Self::Rx, _: &mut net::RxQueue<'_>) {
        RX_MASK[self.0].fetch_or(1 << *lane, Ordering::Relaxed);
    }
}

fn poll() -> [usize; 2] {
    use net::device::DEVICES;
    DEVICES.process_all_rx();
    DEVICES.process_rx_lane_1();
    DEVICES.process_rx_lane_2();
    DEVICES.process_rx_lane_3();
    DEVICES.process_all_tx();
    core::array::from_fn(|i| RX_MASK[i].swap(0, Ordering::Relaxed))
}

// The machine runs one CPU at a time. Vary the number of queues on
// each function and both the worker startup and completion order.
pub fn poll_numa(input: &mut Input) {
    use crate::machine::ffi::POLL_CPU_NODE;
    let counts: [usize; 2] = core::array::from_fn(|_| if input.bool() { 4 } else { 1 });
    let masks = counts.map(|lanes| (1usize << lanes) - 1);
    let first = usize::from(input.bool());
    let owner = usize::from(input.bool());
    let ports: [_; 2] = core::array::from_fn(|i| {
        net::register_queues(["node0", "node1"][i], [2, 0, 0, 0, 1, i as u8], &NODES[i],
            alloc::vec![None], (0..counts[i]).collect()).unwrap()
    });
    let local = |i: usize| core::array::from_fn(|j| if i == j { masks[i] } else { 0 });
    let cpu = |node: usize| POLL_CPU_NODE.store(node as u32, Ordering::Relaxed);
    assert_eq!(poll(), masks);
    ports[first].use_local_poller();
    cpu(1 - first);
    assert_eq!(poll(), local(1 - first));
    cpu(first);
    assert_eq!(poll(), masks); // second worker unavailable
    ports[1 - first].use_local_poller();
    for (node, port) in ports.into_iter().enumerate() {
        assert_eq!(port.poll_node(), Some(node));
        assert_eq!(port.submit_tx(one(udp_frame(1000, 9000, 42))), 1);
    }
    let reaped = || REAPED.each_ref().map(|a| a.load(Ordering::Relaxed));
    cpu(owner);
    assert_eq!(poll(), local(owner));
    assert_eq!(reaped(), [1 - owner, owner]);
    cpu(1 - owner);
    assert_eq!(poll(), local(1 - owner));
    assert_eq!(reaped(), [1, 1]);
    cpu(0);
    for port in ports { port.release_tx_done(); }
    super::audit();
}

pub fn multi_tx(_r: &mut Input) {
    let mac = [2, 4, 6, 8, 10, 12];
    let dev = net::register_queues(
        "multi0",
        mac,
        &DRIVER,
        alloc::vec![0, 1, 2, 3],
        alloc::vec![()],
    )
    .expect("four TX lanes register");

    // Send twice on the same tuple with different payloads. Find the
    // specific queue that grew, even if a higher lane already has frames.
    for port in 1000..1016 {
        let mut previous = None;
        for marker in [0xa1, 0xb2] {
            let frame = udp_frame(port, 5000, marker);
            let bytes = frame.bytes().to_vec();
            let mut expected = out_counts();
            assert_eq!(dev.submit_tx(one(frame)), 1);
            let after = out_counts();
            let lane = (0..4).find(|&i| after[i] > expected[i]).expect("no transmission");
            expected[lane] += 1;
            assert_eq!(after, expected);
            let out = OUT.lock().unwrap_or_else(|e| e.into_inner());
            assert_eq!(out[lane].back(), Some(&bytes));
            if let Some(first) = previous {
                assert_eq!(first, lane, "a flow moved between TX lanes");
            }
            previous = Some(lane);
        }
    }
    drain_all();
    assert!(
        out_counts().iter().filter(|&&count| count != 0).count() >= 3,
        "independent flows were not spread over several TX lanes"
    );
    assert_eq!(out_counts().iter().sum::<usize>(), 32);

    // Toggling steering keeps all four queues registered. New traffic
    // uses lane zero until the control is restored.
    SPREAD.store(false, Ordering::Relaxed);
    let mut baseline = out_counts();
    for port in 1024..1040 {
        assert_eq!(dev.submit_tx(one(udp_frame(port, 5000, port as u8))), 1);
    }
    baseline[0] += 16;
    assert_eq!(out_counts(), baseline);
    SPREAD.store(true, Ordering::Relaxed);

    let arp = frames::arp(GW_MAC, ETH0_MAC, 1, ETH0_MAC, ETH0_IP, [0; 6], GW_IP);
    let mut frame = net::Frame::alloc_tx(arp.len()).unwrap();
    assert!(frame.fill(&arp));
    assert_eq!(dev.submit_tx(one(frame)), 1);
    let out = OUT.lock().unwrap_or_else(|e| e.into_inner());
    assert_eq!(out[0].back(), Some(&arp));
    drop(out);

    let before_single = out_counts();
    let single = net::register_queues(
        "single0",
        [2, 4, 6, 8, 10, 13],
        &DRIVER,
        alloc::vec![0],
        alloc::vec![()],
    )
    .expect("one TX lane still registers");
    for port in 2000..2016 {
        assert_eq!(single.submit_tx(one(udp_frame(port, 5000, port as u8))), 1);
    }
    assert_eq!(out_counts()[0], before_single[0] + 16);
    assert_eq!(out_counts()[1..], before_single[1..]);

    let before_full = out_counts();
    let dev = net::register_queues(
        "full0",
        [2, 4, 6, 8, 10, 14],
        &DRIVER,
        alloc::vec![0, 1, 2, 3],
        alloc::vec![()],
    )
    .expect("a full multi-TX device registers");
    STALL.store(true, Ordering::Relaxed);
    let mut frames = net::FrameQueue::new();
    for i in 0..300 {
        frames.push(udp_frame(9000, 5000, i as u8));
    }
    let (taken, queued, left) = dev.submit_tx_some(frames);
    assert_eq!((taken, queued, left.len()), (256, 256, 44));
    assert_eq!(
        left.peek_bytes().map(|bytes| *bytes.last().unwrap()),
        Some(0)
    );
    assert!(dev.tx_room() != 0, "the other lanes still have room");

    let (taken, queued, left_again) = dev.submit_tx_some(left);
    assert_eq!((taken, queued, left_again.len()), (0, 0, 44));
    STALL.store(false, Ordering::Relaxed);
    // No poll in between. A full lane must offer its old frames to
    // the driver again before rejecting the next run of the same flow.
    assert_eq!(dev.submit_tx(left_again), 44);
    drain_all();
    dev.release_tx_done();
    assert_eq!(
        out_counts().iter().sum::<usize>(),
        before_full.iter().sum::<usize>() + 300
    );
    let out = OUT.lock().unwrap_or_else(|e| e.into_inner());
    let lane = out
        .iter()
        .position(|queue| queue.iter().any(|bytes| bytes.last() == Some(&43)))
        .unwrap();
    assert_eq!(out[lane].back().and_then(|bytes| bytes.last()), Some(&43));
    drop(out);

    POLLED.0.store(0, Ordering::Relaxed);
    let polled = net::register_queues(
        "polled0",
        [2, 4, 6, 8, 10, 15],
        &POLLED,
        alloc::vec![None],
        alloc::vec![()],
    )
    .expect("polled NIC registers");
    assert_eq!(polled.submit_tx(one(udp_frame(1234, 5000, 7))), 1);
    drain(0);
    drain(0);
    drain(0);
    assert_eq!(POLLED.0.load(Ordering::Relaxed), 3);
    // Bind passive opens across four queues. A live connection
    // must keep its SYN-ACK queue after balance has been disabled.
    use crate::machine::cmd;
    use crate::world::check::ipv4_parts;
    use net::tcp::TCP;
    use netwire::{tcp as seg, IP_PROTO_TCP};
    let dev = net::Nic::find("multi0").unwrap();
    dev.set_ip(ETH0_IP);
    dev.set_mask(crate::world::MASK);
    let listener = TCP.listen(&dev, 8000).unwrap();
    assert!(cmd::run("net tx multi0").contains("balance=0"));
    assert!(cmd::run("net tx multi0 balance=on").contains("balance=1"));
    let send = |port, seq, ack, flags, payload: &[u8]| {
        let s = frames::tcp(GW_IP, ETH0_IP, port, 8000, seq, ack, flags, u16::MAX, &[], payload, Sum::Right);
        TCP.process(&dev, &frames::ipv4(mac, GW_MAC, &Ip::new(GW_IP, ETH0_IP, IP_PROTO_TCP), &s));
    };
    let mut connections = Vec::new();
    for i in 0..4 {
        let port = 30100 + i as u16;
        let mut expected = out_counts();
        send(port, 41, 0, seg::SYN, &[]);
        expected[i] += 1;
        assert_eq!(out_counts(), expected);
        let ack = {
            let out = OUT.lock().unwrap_or_else(|e| e.into_inner());
            let reply = ipv4_parts(out[i].back().unwrap()).unwrap().l4;
            assert_eq!(seg::flags(reply), seg::SYN | seg::ACK_FLAG);
            seg::seq(reply).wrapping_add(1)
        };
        send(port, 42, ack, seg::ACK_FLAG, &[]);
        connections.push((port, ack, TCP.accept(listener, 1).unwrap()));
    }
    assert!(cmd::run("net tx multi0 balance=off").contains("balance=0 bindings=4"));
    for (i, (port, ack, conn)) in connections.into_iter().enumerate() {
        let mut expected = out_counts();
        cmd::run(if i % 2 == 0 { "net tx multi0 unlock=early" } else { "net tx multi0 unlock=move" });
        assert_eq!(TCP.send(conn, &[i as u8; 500], 100), 500);
        expected[i] += 1;
        assert_eq!(out_counts(), expected);
        send(port, 42, ack.wrapping_add(500), seg::ACK_FLAG, b"still here");
        expected[i] += 1;
        assert_eq!(out_counts(), expected);
        TCP.abort(conn);
    }
    TCP.close(listener);
    let until = sched::now() + 1_000_000_000;
    while sched::now() < until { sched::world_wait(until); }
    dev.release_tx_done();
    super::audit();
}
