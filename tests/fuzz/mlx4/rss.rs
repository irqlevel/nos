//! RSS indirection-QP context bytes. Run by `tests/mlx4-test.py`.

#[path = "../../../src/crates/drivers/net/mlx4/src/rss.rs"]
mod rss;

fn be32(bytes: &[u8], at: usize) -> u32 {
    u32::from_be_bytes(bytes[at..at + 4].try_into().unwrap())
}

#[test]
fn context_names_a_consecutive_qp_range() {
    let mut bytes = [0xa5u8; rss::BYTES];
    rss::write(&mut bytes, 0x123456, 4, true);
    assert_eq!(be32(&bytes, 0), 0x0200_0000 | 0x123456);
    assert_eq!(be32(&bytes, 4), 0x123456);
    assert_eq!(&bytes[8..10], &[0, 0]);
    assert_eq!(bytes[10], 1);
    assert_eq!(bytes[11], 0x3f);
    assert_eq!(&bytes[12..52], &rss::KEY);
    assert_eq!(be32(&bytes, 52), 0x123456);
    assert_eq!(rss::QP_FLAG, 1 << 13);
    assert_eq!(rss::AT, 0x18 + 0x24);
}

#[test]
fn queue_count_is_a_power_of_two_in_the_context() {
    for queues in [2, 4, 8, 16, 32] {
        let mut bytes = [0u8; rss::BYTES];
        rss::write(&mut bytes, 0x400, queues, false);
        assert_eq!(be32(&bytes, 0), (queues.trailing_zeros() << 24) | 0x400);
    }
}

#[test]
fn udp_can_be_left_on_the_default_queue() {
    let mut bytes = [0u8; rss::BYTES];
    rss::write(&mut bytes, 0x280, 4, false);
    assert_eq!(bytes[11], 0x3c);
    assert_eq!(be32(&bytes, 52), 0);
}

#[test]
#[should_panic]
fn one_queue_has_no_indirection() {
    rss::write(&mut [0u8; rss::BYTES], 0x280, 1, true);
}

#[test]
#[should_panic]
fn a_non_power_of_two_range_is_refused() {
    rss::write(&mut [0u8; rss::BYTES], 0x280, 3, true);
}

#[test]
#[should_panic]
fn a_short_mailbox_is_refused() {
    rss::write(&mut [0u8; rss::BYTES - 1], 0x280, 4, true);
}

#[test]
#[should_panic]
fn a_range_past_the_qpn_bits_is_refused() {
    rss::write(&mut [0u8; rss::BYTES], 0xff_fffe, 4, true);
}

#[test]
fn data_qps_follow_the_tx_qps_inside_the_table() {
    assert_eq!(rss::data_qpn(0x200, 0, 4), 0x302);
    assert_eq!(rss::data_qpn(0x200, 1, 4), 0x306);
    assert!(rss::data_qpn(0x200, 1, 4) + 3 < 1024);
}

#[test]
fn every_port_lane_has_its_own_busy_bit() {
    let mut mask = 0;
    for port in 1..=2 {
        for lane in 0..4 {
            let bit = rss::busy_bit(port, lane, 4);
            assert_eq!(mask & bit, 0, "port {port} lane {lane} repeats a bit");
            mask |= bit;
        }
    }
    assert_eq!(mask, 0xff);
    assert_ne!(rss::busy_bit(1, 1, 4), rss::busy_bit(2, 0, 4));
}

#[test]
fn standard_toeplitz_needs_no_flags2() {
    assert_eq!(rss::queues(1 << 40, 0), 4);
    assert_eq!(rss::queues(0, 1), 4);
    assert_eq!(rss::queues(0, 2), 4);
    assert_eq!(rss::queues(0, 0), 1);
    assert_eq!(rss::queues(0xeeff1f9df677ebef, 0xb4fd0000), 4);
}
