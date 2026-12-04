//! X552 RSS configuration: four lanes, a flow kept to one of them.

use crate::regs::*;

pub const QUEUES: usize = 4;
pub const RETA_WORDS: usize = 128;
pub const OTHER_VECTOR: usize = QUEUES;

pub const KEY: [u32; 10] = [
    0xda56_5a6d,
    0xc20e_5b25,
    0x3d25_6741,
    0xb08f_a343,
    0xcb2b_cad0,
    0xb430_7bae,
    0xa32d_cb77,
    0x0cf2_3080,
    0x3bb7_426a,
    0xfa01_acbe,
];

pub const fn reta_word(index: usize) -> u32 {
    (index % QUEUES) as u32 * 0x0101_0101
}

pub const fn mrqc() -> u32 {
    MRQC_RSSEN
        | MRQC_RSS_IPV4_TCP
        | MRQC_RSS_IPV4
        | MRQC_RSS_IPV4_UDP
        | MRQC_RSS_IPV6
        | MRQC_RSS_IPV6_TCP
        | MRQC_RSS_IPV6_UDP
}

pub const fn psrtype() -> u32 {
    PSRTYPE_ALL | (1 << PSRTYPE_RQPL_SHIFT)
}

pub const fn ivar(pair: usize) -> u32 {
    let even = IVAR_VALID | (pair * 2) as u32;
    let odd = even + 1;
    even | (even << 8) | (odd << 16) | (odd << 24)
}
