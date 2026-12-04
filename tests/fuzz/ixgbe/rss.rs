#![allow(dead_code)]

#[path = "../../../src/crates/drivers/net/ixgbe/src/regs.rs"]
mod regs;
#[path = "../../../src/crates/drivers/net/ixgbe/src/rss.rs"]
mod rss;

#[test]
fn four_lanes_share_the_indirection_table_evenly() {
    assert_eq!(rss::QUEUES, 4);
    assert_eq!(rss::OTHER_VECTOR, 4);
    assert_eq!(rss::RETA_WORDS * 4, 512);
    for index in 0..16 {
        assert_eq!(rss::reta_word(index), (index % 4) as u32 * 0x0101_0101);
    }
}

#[test]
fn hash_fields_cover_tcp_udp_and_plain_ip() {
    assert_eq!(rss::mrqc(), 0x00f3_0001);
    assert_eq!(rss::psrtype(), 0x2000_1330);
}

#[test]
fn each_queue_pair_has_its_own_msix_vector() {
    assert_eq!(rss::ivar(0), 0x8181_8080);
    assert_eq!(rss::ivar(1), 0x8383_8282);
}

#[test]
fn toeplitz_key_is_the_standard_forty_bytes() {
    assert_eq!(rss::KEY.len(), 10);
    assert_eq!(rss::KEY[0], 0xda56_5a6d);
    assert_eq!(rss::KEY[9], 0xfa01_acbe);
}
