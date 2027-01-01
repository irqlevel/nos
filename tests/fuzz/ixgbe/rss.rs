#![allow(dead_code)]

#[path = "../../../src/crates/drivers/net/ixgbe/src/regs.rs"]
mod regs;
#[path = "../../../src/crates/drivers/net/ixgbe/src/rss.rs"]
mod rss;

#[test]
fn budget_posted_buffers_before_first_packet() {
    let ample = 1 << 24;
    assert_eq!(rss::pool(4096, 0, 0, 1024, ample), 4096);
    assert_eq!(rss::pool(4096, 0, 1, 1024, ample), 10240);
    assert_eq!(rss::pool(4096, 0, 2, 1024, ample), 16384);
    assert_eq!(rss::pool(4096, 0, 2, 1024, 8192 * 16), 8192);
    assert_eq!(rss::pool(4096, 0, 2, 1024, 8192), 4096);
    assert_eq!(rss::pool(32768, 24576, 4, 1024, ample), 40960);
    assert_eq!(rss::pool(32768, 32768, 4, 1024, ample), 32768);
    assert_eq!(rss::pool(4096, 0, usize::MAX, usize::MAX, ample), 65536);
}

#[test]
fn four_lanes_share_the_indirection_table_evenly() {
    assert_eq!(rss::QUEUES, 4);
    assert_eq!(rss::OTHER_VECTOR, 4);
    assert_eq!(rss::reta_registers(regs::Mac::X552) * 4, 512);
    assert_eq!(rss::reta_registers(regs::Mac::I82599) * 4, 128);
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

#[test]
fn legacy_table_stops_before_the_key_and_never_uses_ereta() {
    use regs::Mac::*;
    for mac in [I82599, X552] {
        let mut lanes = [0; 4];
        for i in 0..rss::reta_registers(mac) {
            let at = rss::reta_offset(mac, i).unwrap();
            assert_eq!(at, if i < 32 { 0x5c00 + 4*i } else { 0xee80 + 4*(i - 32) });
            for q in rss::reta_word(i).to_le_bytes() { lanes[q as usize] += 1; }
        }
        assert_eq!(lanes, [rss::reta_registers(mac); 4]);
        assert_eq!(rss::reta_offset(mac, rss::reta_registers(mac)), None);
        assert_eq!(rss::reta_offset(mac, usize::MAX), None);
    }
    assert_eq!(rss::reta_offset(I82599, 32), None);
    assert_eq!(rss::reta_offset(X552, 32), Some(0xee80));
}
