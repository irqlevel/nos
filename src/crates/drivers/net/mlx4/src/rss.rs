//! ConnectX-3's RSS context in a QP's primary path (include/linux/mlx4/qp.h).
#![forbid(unsafe_code)]

pub const QP_FLAG: u32 = 1 << 13;

pub const RX_MIN: u32 = 256;
const RX_DEEP: u32 = 1024;

/// One tunnel between two hosts hashes to one lane. Keep space for a
/// burst of several segmented guest sends while the softirq is busy.
/// A CQ must advertise at least one entry more than the chosen depth.
pub fn rx_depth(log_cqes: u8, log_wqes: u8, free_pages: u64) -> u32 {
    let order = RX_DEEP.ilog2();
    if u32::from(log_cqes) > order && u32::from(log_wqes) >= order && free_pages >= 1 << 18 {
        RX_DEEP
    } else {
        RX_MIN
    }
}

/// `pri_path` (0x18 in the QP context) plus RSS's 0x24 offset within it.
pub const AT: usize = 0x3c;
pub const BYTES: usize = 56;
pub const KEY: [u8; 40] = [
    0x6d, 0x5a, 0x56, 0xda, 0x25, 0x5b, 0x0e, 0xc2,
    0x41, 0x67, 0x25, 0x3d, 0x43, 0xa3, 0x8f, 0xb0,
    0xd0, 0xca, 0x2b, 0xcb, 0xae, 0x7b, 0x30, 0xb4,
    0x77, 0xcb, 0x2d, 0xa3, 0x80, 0x30, 0xf2, 0x0c,
    0x6a, 0x42, 0xb7, 0x3b, 0xbe, 0xac, 0x01, 0xfa,
];

const UDP_IPV6: u8 = 1 << 0;
const UDP_IPV4: u8 = 1 << 1;
const TCP_IPV6: u8 = 1 << 2;
const IPV6: u8 = 1 << 3;
const TCP_IPV4: u8 = 1 << 4;
const IPV4: u8 = 1 << 5;
const HASH_TOEPLITZ: u8 = 1;

/// The standard Toeplitz path needs no flags2 bits; they describe alternative
/// hash functions. UDP_RSS is a capability in its own right.
pub fn queues(flags: u64, flags2: u32) -> u32 {
    if flags & (1 << 40) != 0 || flags2 & 0b11 != 0 { 4 } else { 1 }
}

/// First data QPN for a zero-based port index, directly after the TX QPs.
pub fn data_qpn(base_sqpn: u32, port: u32, queues: u32) -> u32 {
    base_sqpn + 256 + 2 + port * queues
}

/// The shared HCA's busy bit for a port's lane. The lane stride is the net
/// layer's full lane count, also when a port fell back to one queue.
pub fn busy_bit(port: u8, lane: usize, lanes: usize) -> u32 {
    assert!(port != 0 && lanes != 0 && lanes <= u32::BITS as usize);
    assert!(lane < lanes);
    let base = usize::from(port - 1) * lanes;
    assert!(base + lanes <= u32::BITS as usize);
    1u32 << (base + lane)
}

fn be32(bytes: &mut [u8], at: usize, value: u32) {
    bytes[at..at + 4].copy_from_slice(&value.to_be_bytes());
}

/// Write the context of an indirection QP whose data QPs are the `queues`
/// consecutive numbers from `base_qpn`. The non-hashed default is queue zero.
pub fn write(bytes: &mut [u8], base_qpn: u32, queues: u32, udp: bool) {
    assert!(bytes.len() >= BYTES);
    assert!(queues > 1 && queues.is_power_of_two());
    assert!(base_qpn.checked_add(queues - 1).is_some_and(|last| last <= 0xff_ffff));
    bytes[..BYTES].fill(0);
    be32(bytes, 0, (queues.trailing_zeros() << 24) | base_qpn);
    be32(bytes, 4, base_qpn);
    bytes[10] = HASH_TOEPLITZ;
    bytes[11] = TCP_IPV6 | IPV6 | TCP_IPV4 | IPV4 | if udp { UDP_IPV6 | UDP_IPV4 } else { 0 };
    bytes[12..52].copy_from_slice(&KEY);
    if udp {
        be32(bytes, 52, base_qpn);
    }
}
