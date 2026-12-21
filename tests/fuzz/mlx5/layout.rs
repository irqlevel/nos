//! `src/layout.rs`: bit fields, command headers and signatures (PRM 7.14).
//! Run by `tests/mlx5-test.py`.
// Adapted from stormnic-mlx5 (MIT), see the driver directory for LICENSE and NOTICE.
#[allow(dead_code)]
#[path = "../../../src/crates/drivers/net/mlx5/src/layout.rs"]
mod layout;
use layout::*;

fn xor(b: &[u8]) -> u8 {
    b.iter().fold(0, |a, &x| a ^ x)
}

#[test]
fn fields_are_big_endian_dword_bits() {
    let mut b = [0u8; 8];
    put(&mut b, 0, 31, 16, 0x0102);
    put(&mut b, 4, 15, 0, 0xabcd);
    assert_eq!(b, [0x01, 0x02, 0, 0, 0, 0, 0xab, 0xcd]);
    assert_eq!(get(&b, 0, 31, 16), 0x0102);
    assert_eq!(get(&b, 4, 7, 0), 0xcd);
    // A field leaves its neighbours alone and is truncated to its width.
    put(&mut b, 0, 3, 0, 0xff);
    assert_eq!(b[3], 0x0f);
    assert_eq!(get(&b, 0, 31, 16), 0x0102);
    put(&mut b, 0, 31, 0, 0xdead_beef);
    assert_eq!(get(&b, 0, 31, 0), 0xdead_beef);
}

#[test]
fn sixty_four_bit_values_are_high_dword_first() {
    let mut b = [0u8; 8];
    put64(&mut b, 0, 0x1122_3344_5566_7788);
    assert_eq!(b, [0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88]);
}

#[test]
fn command_header() {
    let mut b = [0u8; 16];
    header(&mut b, op::QUERY_HCA_CAP, 1);
    assert_eq!(&b[..8], &[0x01, 0x00, 0, 0, 0, 0, 0, 1]);
}

#[test]
fn entry_signature_makes_the_xor_ff() {
    let mut e = [0u8; entry::SIZE];
    e[entry::TYPE] = entry::TYPE_PCIE;
    e[entry::IN_LEN + 3] = 0x10;
    e[entry::IN_INLINE] = 0x01;
    e[entry::TOKEN] = 0x5a;
    e[entry::SIG] = sig::entry(&e);
    assert_eq!(xor(&e), 0xff);
}

#[test]
fn mailbox_signatures_make_both_xors_ff() {
    let mut m = [0u8; mbox::SIZE];
    for (i, b) in m[..mbox::DATA].iter_mut().enumerate() {
        *b = i as u8;
    }
    m[mbox::NEXT + 6] = 0x04;
    m[mbox::BLOCK_NUM + 3] = 2;
    m[mbox::TOKEN] = 0x33;
    let (ctrl, all) = sig::mailbox(&m);
    m[mbox::CTRL_SIG] = ctrl;
    m[mbox::SIG] = all;
    // The control part with the signature byte taken as 0, and the block.
    let mut c = m[mbox::DATA..].to_vec();
    *c.last_mut().unwrap() = 0;
    assert_eq!(xor(&c), 0xff);
    assert_eq!(xor(&m), 0xff);
}

#[test]
fn names() {
    assert_eq!(op_name(op::INIT_HCA), "INIT_HCA");
    assert_eq!(status_name(0x03), "BAD_PARAM");
    assert_eq!(delivery_name(0x1), "signature error");
    assert_eq!(health_name(0x7), "DEAD_IRISC");
}

#[test]
fn minimum_frame_is_all_inline_in_two_wqebbs() {
    let frame: Vec<u8> = (0..60u8).collect();
    let mut w = [0u8; wqe::MAX];
    let bbs = wqe::send(&mut w, 0x1234, 0x56, &frame, 0x100, 0x1000);
    // ctrl + eth (1 + ceil(58/16) = 5) = 6 octowords → 2 WQEBBs.
    assert_eq!(get(&w, 0x04, 5, 0), 6);
    assert_eq!(bbs, 2);
    assert_eq!(get(&w, 0x00, 23, 8), 0x1234);
    assert_eq!(get(&w, 0x00, 7, 0), 0x0a);
    assert_eq!(get(&w, 0x04, 31, 8), 0x56);
    assert_eq!(w[0x0b], 0x08);
    assert_eq!(get(&w, 0x1c, 25, 16), 60);
    assert_eq!(&w[0x1e..0x1e + 60], &frame[..]);
}

#[test]
fn small_frame_fits_one_wqebb() {
    let frame = [0xaau8; 18];
    let mut w = [0u8; wqe::MAX];
    // ctrl + eth (1 + 1) = 3 octowords.
    assert_eq!(wqe::send(&mut w, 0, 1, &frame, 0, 0), 1);
    assert_eq!(get(&w, 0x04, 5, 0), 3);
}

#[test]
fn long_frame_inlines_the_headers_and_points_at_the_rest() {
    let frame = vec![0x55u8; 1514];
    let mut w = [0u8; wqe::MAX];
    let bbs = wqe::send(&mut w, 7, 9, &frame, 0xabcd, 0x2000);
    assert_eq!(bbs, 2);
    assert_eq!(get(&w, 0x04, 5, 0), 8);
    assert_eq!(get(&w, 0x1c, 25, 16), wqe::INLINE_MAX as u32);
    // The pointer segment is the eighth octoword.
    assert_eq!(get(&w, 0x70, 31, 31), 0);
    assert_eq!(get(&w, 0x70, 30, 0), (1514 - wqe::INLINE_MAX) as u32);
    assert_eq!(get(&w, 0x74, 31, 0), 0xabcd);
    assert_eq!(u64::from_be_bytes(w[0x78..0x80].try_into().unwrap()), 0x2000 + wqe::INLINE_MAX as u64);
}

#[test]
fn read_counters_without_resetting_them() {
    let p = counters::port_request();
    assert_eq!(get(&p, 0, 31, 16), op::ACCESS_REG.into());
    assert_eq!(get(&p, 4, 15, 0), 1);
    assert_eq!(&p[10..12], &[0x50, 8]);
    assert_eq!(&p[16..20], &[0, 1, 0, 1]);
    assert!(p[20..].iter().all(|b| *b == 0));
    let q = counters::queue_request(0xa5);
    assert_eq!(&q[..2], &[7, 0x73]);
    assert!(q[2..31].iter().all(|b| *b == 0));
    assert_eq!(q[31], 0xa5);

    let mut reply = [0; 0x110];
    for (i, off) in [0x20, 0x28, 0x30, 0x48, 0x50, 0x58].into_iter().enumerate() {
        reply[off..off+8].copy_from_slice(&(0x1_0000_0000u64 + i as u64).to_be_bytes());
    }
    let v = counters::port(&reply);
    assert_eq!([v.rx_unicast, v.rx_discards, v.rx_errors, v.tx_unicast, v.tx_discards, v.tx_errors],
        [0x1_0000_0000, 0x1_0000_0001, 0x1_0000_0002, 0x1_0000_0003, 0x1_0000_0004, 0x1_0000_0005]);
    let mut queue = [0; 256];
    queue[48..52].copy_from_slice(&0xff001234u32.to_be_bytes());
    assert_eq!(counters::out_of_buffer(&queue), 0xff001234);
}

#[test]
fn cqe_ownership_follows_the_wrap_bit() {
    // Before the device writes anything, nothing is ready.
    assert!(!cqe::ready(cqe::INIT, 0, 4));
    // First pass: owner 0 is software's.
    assert!(cqe::ready(0x20, 3, 4));
    assert!(!cqe::ready(0x21, 3, 4));
    // Second pass (counter 16..31 with 16 entries): owner 1.
    assert!(cqe::ready(0x21, 16, 4));
    assert!(!cqe::ready(0x20, 16, 4));
    // An invalid opcode never is.
    assert!(!cqe::ready(0xf0, 0, 4));
    assert!(!cqe::eqe_ready(1, 0, 6));
    assert!(cqe::eqe_ready(0, 0, 6));
    assert!(cqe::eqe_ready(1, 64, 6));
}

#[path = "../../../src/crates/drivers/net/mlx5/src/cmderr.rs"]
mod cmderr;
use cmderr::Error;

#[test]
fn a_completed_or_unsent_command_is_a_refusal() {
    // The firmware handed the entry back with a delivery or command status,
    // or the command was never posted: what it named may be freed.
    assert!(Error::Delivery(0x01).refused());
    assert!(Error::Status(0x03, 0x1234_5678).refused());
    assert!(Error::TooLong.refused());
}

#[test]
fn a_timeout_or_failed_doorbell_is_not() {
    // The entry may still be the firmware's: MANAGE_PAGES' pages must stay
    // allocated (give_pages keeps them as lent).
    assert!(!Error::Timeout.refused());
    assert!(!Error::Pci.refused());
}

#[test]
fn errors_still_say_what_happened() {
    assert_eq!(format!("{}", Error::Timeout), "timed out after 60 s");
    assert_eq!(format!("{}", Error::Pci), "PCI I/O access failed");
    assert!(format!("{}", Error::Delivery(0x01)).starts_with("delivery status 0x1"));
}

#[test]
fn packet_lengths_and_high_dma_addresses() {
    // At the last WQEBB of a ring, a two-block WQE wraps the producer
    // counter too. The data segment must still point past the inline bytes.
    let base = (2u64 << 40) - 4096;
    let bytes: Vec<_> = (0..1518).map(|i| (i * 13) as u8).collect();
    for len in 14..=bytes.len() {
        let mut w = [0xff; wqe::MAX];
        let count = wqe::send(&mut w, u16::MAX, 17, &bytes[..len], 9, base);
        let ds = get(&w, 4, 5, 0) as usize;
        assert_eq!(count, ds.div_ceil(4));
        assert!((1..=2).contains(&count));
        assert_eq!(get(&w, 0, 23, 8), 65535);
        let n = get(&w, 0x1c, 25, 16) as usize;
        assert_eq!(n, len.min(wqe::INLINE_MAX));
        assert_eq!(&w[0x1e..0x1e + n], &bytes[..n]);
        if len > n {
            let at = (ds - 1) * 16;
            assert_eq!(get(&w, at, 30, 0) as usize, len - n);
            assert_eq!(get(&w, at + 4, 31, 0), 9);
            assert_eq!(&w[at + 8..at + 16], &(base + n as u64).to_be_bytes());
        }
    }
}

#[test]
fn tcp_checksum_descriptors() {
    let mut w = [0xffu8; wqe::MAX];
    let payload = [0x55; 1514];
    wqe::send(&mut w, 7, 9, &payload, 5, 0x3000);
    let mut expected = w;
    assert_eq!(expected[0x14], 0);
    expected[0x14] = 0xc0;
    wqe::tcp_checksum(&mut w);
    assert_eq!(w, expected);
    wqe::send(&mut w, 7, 9, &payload, 5, 0x3000);
    assert_eq!(w[0x14], 0);

    // L2/3/4 OK and IPv4. Verify all L4 encodings and every veto.
    for kind in 0..8 {
        let word = 0x0708_0000 | (kind << 20);
        assert_eq!(cqe::tcp_verified(word, 0, 0x21), matches!(kind, 1 | 3 | 4));
        for bit in [24, 25, 26, 23, 18, 19, 17, 16] {
            assert!(!cqe::tcp_verified(word ^ (1 << bit), 0, 0x20));
        }
        assert!(!cqe::tcp_verified(word, 2, 0x20));
        assert!(!cqe::tcp_verified(word, 0, 0x24));
    }
}

#[test]
fn tcp_rss_steers_only_ipv4_tcp_to_four_independent_queues() {
    let ids = [0x345, 0x10000, 0xabcdef, 0x101010];
    let r = rss::rqt(ids);
    assert_eq!(&r[0..2], &[0x09, 0x16]);
    assert_eq!(r.len(), 0x120);
    assert_eq!(&r[0x34..0x3c], &[0, 0, 0, 4, 0, 0, 0, 4]);
    for (n, id) in ids.iter().enumerate() {
        let start = 0x110 + n * 4;
        assert_eq!(&r[start..start + 4], &id.to_be_bytes());
    }
    let key = core::array::from_fn(|i| (i + 1) as u8);
    let t = rss::tir(0x55, 0x1234, &key);
    assert_eq!(t[0x24], 0x10);
    assert_eq!(&t[0x3c..0x48], &[0, 0, 0, 0, 0, 0, 0x12, 0x34, 0x20, 0, 0, 0x55]);
    assert_eq!(&t[0x48..0x70], &key);
    assert_eq!(&t[0x70..0x78], &[0, 0, 0, 15, 0, 0, 0, 0]);
    let g = rss::group(3);
    assert_eq!(g[0x3f], 1);
    let mut mask = [0; 512];
    mask[6] = 0xff;
    mask[7] = 0xff;
    mask[16] = 0xff;
    assert_eq!(&g[0x40..0x240], &mask);
    let f = rss::enable(3, 5, 7);
    let mut fields = [0; 512];
    fields[6] = 8;
    fields[16] = 6;
    assert_eq!(&f[0x80..0x280], &fields);
    assert_eq!(get(&f, 0x44, 31, 0), 5);
    assert_eq!(&f[0x340..0x344], &[2, 0, 0, 7]);
    let delete = rss::disable(3);
    for cmd in [&f[..], &delete[..]] {
        assert_eq!(get(cmd, 0x14, 23, 0), 3);
        assert_eq!(get(cmd, 0x20, 31, 0), 0);
    }
}

#[test]
fn receive_credits_require_a_prepared_ring() {
    for cap in [refill::NORMAL, refill::DEEP] {
        assert_eq!(refill::target("1024", cap), Some(1024));
        for bad in ["0", "1023", "-1", "1025", "8192", "1024x", ""] {
            assert_eq!(refill::target(bad, cap), None);
        }
    }
    assert_eq!(refill::target("2048", 1024), None);
    assert_eq!(refill::target("4096", 1024), None);
    assert_eq!(refill::target("2048", 4096), Some(2048));
    assert_eq!(refill::target("4096", 4096), Some(4096));
}

#[test]
fn live_depth_changes_never_repost_a_live_descriptor() {
    for capacity in [refill::NORMAL, refill::DEEP] {
        // Keep absolute ordinals in the model. The real counters wrap
        // independently at 32 and 16 bits, the ring itself much sooner.
        let mut consumer = u64::from(u32::MAX) - 25_000;
        let mut producer = consumer + refill::NORMAL as u64;
        let mut live = vec![None; capacity];
        for i in consumer..producer {
            live[i as usize % capacity] = Some(i);
        }
        for step in 0..15_000 {
            let n = [0, 1, 63, 64, 32, 7, 64][step % 7];
            let depth = [4096, 1024, 2048, 4096, 1024][(step / 125) % 5].min(capacity);
            for _ in 0..n {
                let slot = refill::slot(consumer as u32, capacity);
                assert_eq!(slot, refill::slot(consumer as u16 as u32, capacity));
                assert_eq!(live[slot].take(), Some(consumer));
                consumer += 1;
            }
            let pc = refill::producer(producer as u16, consumer as u32, depth);
            let fresh = pc.wrapping_sub(producer as u16);
            let goal = producer.max(consumer + depth as u64);
            assert_eq!(producer + u64::from(fresh), goal);
            while producer < goal {
                let slot = producer as usize % capacity;
                assert_eq!(live[slot].replace(producer), None);
                producer += 1;
            }
            assert!(producer - consumer <= capacity as u64);
        }
    }
}

#[test]
fn receive_credits_can_grow_idle_but_shrink_only_as_frames_arrive() {
    assert_eq!(refill::producer(1024, 0, 4096), 4096);
    assert_eq!(refill::producer(4096, 0, 1024), 4096);
    assert_eq!(refill::producer(4096, 3072, 1024), 4096);
    assert_eq!(refill::producer(4096, 3073, 1024), 4097);
}

fn tcp_payload(seq: u32, n: usize) -> Vec<u8> {
    let mut b = vec![0; lso::HEADER + n];
    b[12..15].copy_from_slice(&[0x08, 0, 0x45]);
    b[16..18].copy_from_slice(&((n + 40) as u16).to_be_bytes());
    b[22] = 64;
    b[23] = 6;
    b[24..26].copy_from_slice(&[1, 2]);
    b[26..34].copy_from_slice(&[10, 0, 0, 1, 10, 0, 0, 2]);
    b[34..38].copy_from_slice(&[12, 34, 56, 78]);
    b[38..42].copy_from_slice(&seq.to_be_bytes());
    b[46..50].copy_from_slice(&[0x50, 0x18, 0x12, 0x34]);
    b
}

#[test]
fn lso_caps_bound_the_gather_list() {
    let mut g = [0; 0x54];
    let mut e = [0; 4];
    put(&mut g, 0x50, 15, 0, 256);
    put(&mut e, 0, 20, 16, 16);
    assert_eq!(lso::limits(&g, &e), (0, 0));
    e[0] |= 0x80;
    assert_eq!(lso::limits(&g, &e), (8 * 1460, 8));
    put(&mut g, 0x50, 15, 0, 128);
    put(&mut e, 0, 20, 16, 11);
    assert_eq!(lso::limits(&g, &e), (2048, 2));
    put(&mut e, 0, 20, 16, 0);
    assert_eq!(lso::limits(&g, &e), (0, 0));
}

#[test]
fn lso_checks_the_entire_tuple_window_flags_and_sequence() {
    let first = tcp_payload(0xffff_fc00, 1460);
    let next = tcp_payload(436, 1460);
    let mut run = lso::Run::new(&first, 8, 12000, 4).unwrap();
    assert!(run.accepts(&next));
    for i in 0..lso::HEADER {
        if i == 24 || i == 25 { continue; }
        let mut bad = next.clone();
        bad[i] ^= 1;
        assert!(!run.accepts(&bad), "header byte {i}");
    }
    assert!(!run.accepts(&first));
    assert!(!run.accepts(&next[..53]));
    assert!(!run.accepts(&tcp_payload(436, 255)));
    assert!(lso::Run::new(&first, 8, 12000, 1).is_none());
    assert!(lso::Run::new(&first, 1, 12000, 4).is_none());
    assert!(lso::Run::new(&first, 8, 1600, 4).is_none());
    assert!(!lso::Run::new(&first, 8, 2048, 4).unwrap().accepts(&next));
    let tail = tcp_payload(436, 1000);
    assert!(run.accepts(&tail));
    let mut w = [0; lso::MAX];
    run.add(&mut w, tail.len(), 99, 0x2000);
    assert!(!run.accepts(&tcp_payload(1436, 1460)));
    assert_eq!(run.finish(&mut w, 65535, 7, 99, 0x1000), 2);
    assert_eq!(get(&w, 0x70, 31, 0), 1000);
    assert_eq!(&w[46..48], &2500u16.to_be_bytes());
}

#[test]
fn lso_layout_holds_the_headers_once_and_every_payload_exactly_once() {
    let mut first = tcp_payload(100, 1460);
    for room in 2..=6 {
        let mut run = lso::Run::new(&first, 8, 16_384, room).unwrap();
        let mut w = [0; lso::MAX];
        let mut n = 1;
        let base = 0x7f_1234_0000u64;
        while n < 10 {
            let b = tcp_payload(100 + n * 1460, 1460);
            if !run.accepts(&b) { break; }
            run.add(&mut w, b.len(), 0x88aa, base + 4096 * u64::from(n));
            n += 1;
        }
        let blocks = run.finish(&mut w, 0xfffe, 0x123456, 0x88aa, base);
        assert!(blocks <= room);
        assert_eq!(n as usize, (4 * room - 6).min(8));
        assert_eq!(&w[0..4], &[0, 0xff, 0xfe, 0x0e]);
        assert_eq!(&w[4..8], &[0x12, 0x34, 0x56, (6 + n) as u8]);
        assert_eq!(w[11], 8);
        assert_eq!(&w[20..24], &[0xc0, 0, 0x05, 0xb4]);
        assert_eq!(&w[28..30], &[0, 54]);
        let mut h = first[..54].to_vec();
        h[16..18].copy_from_slice(&((40 + 1460 * n) as u16).to_be_bytes());
        h[24..26].fill(0);
        assert_eq!(&w[30..84], &h[..]);
        assert!(w[84..96].iter().all(|&b| b == 0));
        for i in 0..n as usize {
            let offset = 96 + 16 * i;
            assert_eq!(get(&w, offset, 31, 0), 1460);
            assert_eq!(get(&w, offset + 4, 31, 0), 0x88aa);
            assert_eq!(&w[offset + 8..offset + 16], &(base + 4096 * i as u64 + 54).to_be_bytes());
        }
    }
    first[47] |= 1; // FIN
    assert!(lso::Run::new(&first, 8, 12000, 4).is_none());
}

// Each set input bit selects the corresponding network-order
// 32-bit slice of the key supplied to the actual TIR.
fn rss_lane(tir: &[u8], tuple: &[u8]) -> u32 {
    let key = &tir[0x48..0x70];
    let mut hash = 0u32;
    for i in 0..tuple.len()*8 {
        if tuple[i / 8] & (0x80 >> (i % 8)) == 0 { continue; }
        let mut word = 0u32;
        for bit in i..i+32 {
            word = (word << 1) | u32::from((key[bit/8] >> (7-bit%8)) & 1);
        }
        hash ^= word;
    }
    hash & 3
}

#[test]
fn port_steering_spreads_four_adjacent_listeners() {
    for source in [false, true] {
        let t = rss::ports(11, 12, source);
        assert_eq!(get(&t, 0x70, 31, 0), if source { 4 } else { 8 });
        for base in [0u16, 39244, 39264, 65532] {
            let mut lanes = [0u16, 1, 2, 3].map(|i| rss_lane(&t, &(base + i).to_be_bytes()));
            lanes.sort();
            assert_eq!(lanes, [0,1,2,3]);
        }
    }
}

#[test]
fn service_steering_covers_one_listener_in_both_directions() {
    for seed in [0, 0x6d, 0xff] {
        let t = rss::service(11, 12, [seed; rss::KEY]);
        assert_eq!(get(&t, 0x70, 31, 0), 15);
        let lane = |src: u32, dst: u32, sport: u16, dport: u16| {
            let mut tuple = [0; 12];
            tuple[0..4].copy_from_slice(&src.to_be_bytes());
            tuple[4..8].copy_from_slice(&dst.to_be_bytes());
            tuple[8..10].copy_from_slice(&sport.to_be_bytes());
            tuple[10..].copy_from_slice(&dport.to_be_bytes());
            rss_lane(&t, &tuple)
        };
        let (a,b) = (0x0afd1901, 0x0afd1902);
        for service in [1, 443, 39244, 65535] {
            for first in [1, 254, 8191, 32767, 49152, 65532] {
                let mut data = [0,1,2,3].map(|i| lane(a,b,first+i,service));
                let mut ack = [0,1,2,3].map(|i| lane(b,a,service,first+i));
                data.sort();
                ack.sort();
                assert_eq!(data, [0,1,2,3]);
                assert_eq!(ack, [0,1,2,3]);
            }
        }
    }
}

#[path = "../../../src/crates/drivers/net/mlx5/src/policy.rs"]
mod policy;
#[path = "../../../src/crates/base/kcore/src/pci/proximity.rs"]
mod proximity;

fn plan(cpus: usize, ports: usize) -> policy::Plan {
    policy::Plan { rss: usize::MAX, tx: usize::MAX, rx: usize::MAX, cpus, ports }
}

#[test]
fn budget_is_for_all_ports_and_an_explicit_pool_wins() {
    let auto = plan(256, 2);
    assert_eq!(auto.pool(0, 1 << 24), 49152);
    for (slot, available) in [(0, 49152), (1, 32768)] {
        let q = auto.queues(slot, available, 1 << 24);
        assert!(q.rss && q.tx && q.deep && q.tune);
    }
    assert_eq!(auto.pool(4096, 1 << 24), 4096);
    let small = auto.queues(0, 4096, 1 << 24);
    assert!(!small.rss && !small.tx && !small.deep && small.tune);
    assert!(!auto.queues(0, 49152, 4096).deep);
    assert!(!plan(1, 2).queues(0, 65536, 1 << 20).rss);
    assert_eq!(plan(128, 0).pool(0, 1 << 24), 0);
    assert_eq!(plan(128, 16).pool(0, 1 << 24), 65536);
    assert_eq!(plan(0, 2).pool(0, 1 << 24), 0);
    assert_eq!(plan(0, 2).queues(0, 65536, 1 << 24), policy::Queues::default());
}

#[test]
fn explicit_indices_are_independent_and_manual_keeps_tuning_off() {
    let mut p = plan(16, 3);
    p.tx = 2;
    p.rss = 0;
    p.rx = 0;
    for cpus in [16, 0] {
        p.cpus = cpus;
        let q = p.queues(0, 32768, 1 << 20);
        assert!(q.deep && q.rss && !q.tx);
        assert_eq!(q.tune, cpus != 0);
        assert_eq!(p.queues(1, 32768, 1 << 20), policy::Queues::default());
        let q = p.queues(2, 32768, 1 << 20);
        assert!(q.tx && !q.deep && !q.rss);
    }
    assert_eq!(policy::segmentation(false, 65536, 8), (0, 0));
    assert_eq!(policy::segmentation(true, 65536, 1), (0, 0));
    assert_eq!(policy::segmentation(true, 1460, 8), (8, 0));
    assert_eq!(policy::segmentation(true, 4 * 1460, 8), (8, 4));
}

fn dsdt(items: &[&[u8]]) -> Vec<u8> {
    let mut d = vec![0; 36];
    d[..4].copy_from_slice(b"DSDT");
    for i in items { d.extend_from_slice(i); }
    let len = d.len() as u32;
    d[4..8].copy_from_slice(&len.to_le_bytes());
    d[9] = d.iter().fold(0u8, |a, v| a.wrapping_sub(*v));
    d
}

fn dev(name: &[u8; 4], body: &[u8]) -> Vec<u8> {
    let n = 6 + body.len();
    let mut d = vec![0x5b, 0x82, (n as u8 & 15) | 0x40, (n >> 4) as u8];
    d.extend_from_slice(name);
    d.extend_from_slice(body);
    d
}

#[test]
fn per_bridge_domains_use_bbn_and_adr_even_with_reopened_scope() {
    // Deliberately use names, buses and domains unrelated to either EPYC.
    let a = dev(b"RTA0", b"\x08_HID\x0cA\xd0\x0a\x08\x08_BBN\x0a\x60\x08_PXM\x0a\x09");
    let mut body = b"\x08_HID\x0cA\xd0\x0a\x03\x14\x0b_BBN\x00\xa4FNC0\x08BASE\x0b\x20\x00\x08NUMD\x0a\x05".to_vec();
    body.extend(dev(b"DEV0", b"\x08_ADR\x0c\x01\x00\x02\x00\x08_PXM\x0a\x07"));
    let b = dev(b"RTB0", &body);
    let ext = b"\x10\x22._SB_RTB0\x14\x0bFNC0\x00\xa4BASE\x14\x0b_PXM\x00\xa4NUMD";
    let d = dsdt(&[&a, &b, ext]);
    assert_eq!(proximity::domain(&d, 0x60, 0), Some(9));
    assert_eq!(proximity::domain(&d, 0x20, 0), Some(5));
    assert_eq!(proximity::domain(&d, 0x20, 0x20001), Some(7));
    assert_eq!(proximity::domain(&d, 0x21, 0), None);
    assert_eq!(proximity::domain(&dsdt(&[&a, &a]), 0x60, 0), None);
    assert_eq!(proximity::domain(&dsdt(&[&b, ext, ext]), 0x20, 0), None);
    let mut bad = d.clone();
    bad[9] ^= 1;
    assert_eq!(proximity::domain(&bad, 0x20, 0), None);
    for n in 0..b.len() {
        assert_eq!(proximity::domain(&dsdt(&[&b[..n], ext]), 0x20, 0), None);
    }
    let cycle = dev(b"NIC0", b"\x08_HID\x0cA\xd0\x0a\x08\x08_BBN\x00\x14\x0b_PXM\x00\xa4_PXM");
    assert_eq!(proximity::domain(&dsdt(&[&cycle]), 0, 0), None);
}

#[test]
fn tuple_steering_covers_aligned_blocks_of_ephemeral_ports() {
    for seed in [0, 0x6d, 0xff] {
        let t = rss::balanced(11, 12, [seed; rss::KEY]);
        assert_eq!(get(&t, 0x70, 31, 0), 15);
        for (src, dst) in [(true, false), (false, true), (true, true)] {
            let mut lanes = [0u16,1,2,3].map(|i| {
                let mut tuple = [seed; 12];
                let a = 52148 + if src { i } else { 1 };
                let b = 8092 + if dst { i } else { 3 };
                tuple[8..10].copy_from_slice(&a.to_be_bytes());
                tuple[10..].copy_from_slice(&b.to_be_bytes());
                rss_lane(&t, &tuple)
            });
            lanes.sort();
            assert_eq!(lanes, [0,1,2,3]);
        }
    }
}
