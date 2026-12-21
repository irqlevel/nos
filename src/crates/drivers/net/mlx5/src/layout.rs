//! Device structure layouts and the arithmetic on them, also used
//! in the host tests. Every structure is a list of
//! big-endian dwords whose bits the PRM numbers 31..0 within the dword; a
//! field is named here by the byte offset of its dword and its bit range,
//! exactly as the PRM's "Field Descriptions" tables give them.

/// Write `v` into bits `hi..=lo` of the big-endian dword at byte `off`.
pub fn put(b: &mut [u8], off: usize, hi: u32, lo: u32, v: u32) {
    let width = hi - lo + 1;
    let mask = if width == 32 { u32::MAX } else { ((1u32 << width) - 1) << lo };
    let d = u32::from_be_bytes(b[off..off + 4].try_into().unwrap());
    let d = (d & !mask) | ((v << lo) & mask);
    b[off..off + 4].copy_from_slice(&d.to_be_bytes());
}

/// Bits `hi..=lo` of the big-endian dword at byte `off`.
pub fn get(b: &[u8], off: usize, hi: u32, lo: u32) -> u32 {
    let width = hi - lo + 1;
    let d = u32::from_be_bytes(b[off..off + 4].try_into().unwrap());
    if width == 32 {
        d
    } else {
        (d >> lo) & ((1u32 << width) - 1)
    }
}

/// A whole dword.
pub fn put32(b: &mut [u8], off: usize, v: u32) {
    b[off..off + 4].copy_from_slice(&v.to_be_bytes());
}

/// A 64-bit value split over two dwords, high first (PRM addresses).
pub fn put64(b: &mut [u8], off: usize, v: u64) {
    b[off..off + 8].copy_from_slice(&v.to_be_bytes());
}

/// A command input's header (PRM Table 99/100): opcode in 00h 31:16,
/// op_mod in 04h 15:0.
pub fn header(b: &mut [u8], opcode: u16, op_mod: u16) {
    put(b, 0x00, 31, 16, u32::from(opcode));
    put(b, 0x04, 15, 0, u32::from(op_mod));
}

/// Command queue entry (PRM Table 95/96), byte offsets.
pub mod entry {
    pub const SIZE: usize = 0x40;
    /// 00h 31:24.
    pub const TYPE: usize = 0x00;
    pub const TYPE_PCIE: u8 = 0x7;
    pub const IN_LEN: usize = 0x04;
    /// 08h–0Fh; bits 8:0 of the low dword are reserved (512-byte aligned).
    pub const IN_PTR: usize = 0x08;
    pub const IN_INLINE: usize = 0x10;
    pub const OUT_INLINE: usize = 0x20;
    pub const OUT_PTR: usize = 0x30;
    pub const OUT_LEN: usize = 0x38;
    /// 3Ch 31:24 token, 23:16 signature, 7:1 status, 0 ownership.
    pub const TOKEN: usize = 0x3c;
    pub const SIG: usize = 0x3d;
    pub const STATUS_OWN: usize = 0x3f;
}

/// Command interface mailbox block (PRM Table 97/98), byte offsets.
pub mod mbox {
    /// Data bytes per block (00h–1FFh).
    pub const DATA: usize = 0x200;
    /// The whole block, data and control.
    pub const SIZE: usize = 0x240;
    /// 230h–237h; bits 9:0 of the low dword reserved (1 KiB aligned).
    pub const NEXT: usize = 0x230;
    pub const BLOCK_NUM: usize = 0x238;
    /// 23Ch 23:16 token, 15:8 ctrl_signature, 7:0 signature.
    pub const TOKEN: usize = 0x23d;
    pub const CTRL_SIG: usize = 0x23e;
    pub const SIG: usize = 0x23f;
}

/// Signatures (PRM 7.14.1.1.1): a byte that makes the bytewise XOR of the
/// range, signature included, 0xFF. They are checked only when
/// `cmdif_checksum` is enabled (PRM 12.3.3.1); they are always computed.
pub mod sig {
    use super::{entry, mbox};

    fn xor(b: &[u8]) -> u8 {
        b.iter().fold(0, |a, &x| a ^ x)
    }

    /// The entry's signature, from its 64 bytes with the signature 0.
    pub fn entry(e: &[u8; entry::SIZE]) -> u8 {
        let mut e = *e;
        e[entry::SIG] = 0;
        !xor(&e)
    }

    /// A mailbox block's (ctrl_signature, signature), from the block with
    /// both 0. The control part is 200h–23Fh; its reserved bytes are 0, so
    /// the PRM's two descriptions of the range (7.14.1.1.1, Table 98) agree.
    pub fn mailbox(b: &[u8; mbox::SIZE]) -> (u8, u8) {
        let mut b = *b;
        b[mbox::CTRL_SIG] = 0;
        b[mbox::SIG] = 0;
        let ctrl = !xor(&b[mbox::DATA..]);
        b[mbox::CTRL_SIG] = ctrl;
        (ctrl, !xor(&b))
    }
}

/// Command opcodes (PRM Table 127).
pub mod op {
    pub const QUERY_HCA_CAP: u16 = 0x100;
    pub const INIT_HCA: u16 = 0x102;
    pub const TEARDOWN_HCA: u16 = 0x103;
    pub const ENABLE_HCA: u16 = 0x104;
    pub const DISABLE_HCA: u16 = 0x105;
    pub const QUERY_PAGES: u16 = 0x107;
    pub const MANAGE_PAGES: u16 = 0x108;
    pub const SET_HCA_CAP: u16 = 0x109;
    pub const QUERY_ISSI: u16 = 0x10a;
    pub const SET_ISSI: u16 = 0x10b;
    pub const CREATE_MKEY: u16 = 0x200;
    pub const DESTROY_MKEY: u16 = 0x202;
    pub const QUERY_SPECIAL_CONTEXTS: u16 = 0x203;
    pub const CREATE_EQ: u16 = 0x301;
    pub const DESTROY_EQ: u16 = 0x302;
    pub const CREATE_CQ: u16 = 0x400;
    pub const DESTROY_CQ: u16 = 0x401;
    pub const QUERY_VPORT_STATE: u16 = 0x750;
    pub const ALLOC_Q_COUNTER: u16 = 0x771;
    pub const DEALLOC_Q_COUNTER: u16 = 0x772;
    pub const QUERY_Q_COUNTER: u16 = 0x773;
    pub const QUERY_NIC_VPORT_CONTEXT: u16 = 0x754;
    pub const MODIFY_NIC_VPORT_CONTEXT: u16 = 0x755;
    pub const ALLOC_PD: u16 = 0x800;
    pub const DEALLOC_PD: u16 = 0x801;
    pub const ALLOC_UAR: u16 = 0x802;
    pub const DEALLOC_UAR: u16 = 0x803;
    pub const ACCESS_REG: u16 = 0x805;
    pub const ALLOC_TRANSPORT_DOMAIN: u16 = 0x816;
    pub const DEALLOC_TRANSPORT_DOMAIN: u16 = 0x817;
    pub const CREATE_RQT: u16 = 0x916;
    pub const CREATE_TIR: u16 = 0x900;
    pub const DESTROY_TIR: u16 = 0x902;
    pub const CREATE_SQ: u16 = 0x904;
    pub const MODIFY_SQ: u16 = 0x905;
    pub const DESTROY_SQ: u16 = 0x906;
    pub const CREATE_RQ: u16 = 0x908;
    pub const MODIFY_RQ: u16 = 0x909;
    pub const DESTROY_RQ: u16 = 0x90a;
    pub const CREATE_TIS: u16 = 0x912;
    pub const DESTROY_TIS: u16 = 0x914;
    pub const SET_FLOW_TABLE_ROOT: u16 = 0x92f;
    pub const CREATE_FLOW_TABLE: u16 = 0x930;
    pub const DESTROY_FLOW_TABLE: u16 = 0x931;
    pub const CREATE_FLOW_GROUP: u16 = 0x933;
    pub const DESTROY_FLOW_GROUP: u16 = 0x934;
    pub const SET_FLOW_TABLE_ENTRY: u16 = 0x936;
    pub const DELETE_FLOW_TABLE_ENTRY: u16 = 0x938;
}

/// The name of an opcode, for the log.
pub fn op_name(opcode: u16) -> &'static str {
    match opcode {
        op::QUERY_HCA_CAP => "QUERY_HCA_CAP",
        op::INIT_HCA => "INIT_HCA",
        op::TEARDOWN_HCA => "TEARDOWN_HCA",
        op::ENABLE_HCA => "ENABLE_HCA",
        op::DISABLE_HCA => "DISABLE_HCA",
        op::QUERY_PAGES => "QUERY_PAGES",
        op::MANAGE_PAGES => "MANAGE_PAGES",
        op::SET_HCA_CAP => "SET_HCA_CAP",
        op::QUERY_ISSI => "QUERY_ISSI",
        op::SET_ISSI => "SET_ISSI",
        op::CREATE_MKEY => "CREATE_MKEY",
        op::DESTROY_MKEY => "DESTROY_MKEY",
        op::QUERY_SPECIAL_CONTEXTS => "QUERY_SPECIAL_CONTEXTS",
        op::CREATE_EQ => "CREATE_EQ",
        op::DESTROY_EQ => "DESTROY_EQ",
        op::CREATE_CQ => "CREATE_CQ",
        op::DESTROY_CQ => "DESTROY_CQ",
        op::QUERY_VPORT_STATE => "QUERY_VPORT_STATE",
        op::ALLOC_Q_COUNTER => "ALLOC_Q_COUNTER",
        op::DEALLOC_Q_COUNTER => "DEALLOC_Q_COUNTER",
        op::QUERY_Q_COUNTER => "QUERY_Q_COUNTER",
        op::QUERY_NIC_VPORT_CONTEXT => "QUERY_NIC_VPORT_CONTEXT",
        op::MODIFY_NIC_VPORT_CONTEXT => "MODIFY_NIC_VPORT_CONTEXT",
        op::ALLOC_PD => "ALLOC_PD",
        op::DEALLOC_PD => "DEALLOC_PD",
        op::ALLOC_UAR => "ALLOC_UAR",
        op::DEALLOC_UAR => "DEALLOC_UAR",
        op::ACCESS_REG => "ACCESS_REG",
        op::ALLOC_TRANSPORT_DOMAIN => "ALLOC_TRANSPORT_DOMAIN",
        op::DEALLOC_TRANSPORT_DOMAIN => "DEALLOC_TRANSPORT_DOMAIN",
        op::CREATE_RQT => "CREATE_RQT",
        op::CREATE_TIR => "CREATE_TIR",
        op::DESTROY_TIR => "DESTROY_TIR",
        op::CREATE_SQ => "CREATE_SQ",
        op::MODIFY_SQ => "MODIFY_SQ",
        op::DESTROY_SQ => "DESTROY_SQ",
        op::CREATE_RQ => "CREATE_RQ",
        op::MODIFY_RQ => "MODIFY_RQ",
        op::DESTROY_RQ => "DESTROY_RQ",
        op::CREATE_TIS => "CREATE_TIS",
        op::DESTROY_TIS => "DESTROY_TIS",
        op::SET_FLOW_TABLE_ROOT => "SET_FLOW_TABLE_ROOT",
        op::CREATE_FLOW_TABLE => "CREATE_FLOW_TABLE",
        op::DESTROY_FLOW_TABLE => "DESTROY_FLOW_TABLE",
        op::CREATE_FLOW_GROUP => "CREATE_FLOW_GROUP",
        op::DESTROY_FLOW_GROUP => "DESTROY_FLOW_GROUP",
        op::SET_FLOW_TABLE_ENTRY => "SET_FLOW_TABLE_ENTRY",
        op::DELETE_FLOW_TABLE_ENTRY => "DELETE_FLOW_TABLE_ENTRY",
        _ => "?",
    }
}

/// Command delivery status (PRM Table 96, 3Ch 7:1).
pub fn delivery_name(s: u8) -> &'static str {
    match s {
        0x0 => "no error",
        0x1 => "signature error",
        0x2 => "token error",
        0x3 => "bad block number",
        0x4 => "bad output pointer",
        0x5 => "bad input pointer",
        0x6 => "internal error",
        0x7 => "input length error",
        0x8 => "output length error",
        0x9 => "reserved not zero",
        0x10 => "bad command type",
        _ => "?",
    }
}

/// Command return status (PRM Table 128).
pub fn status_name(s: u8) -> &'static str {
    match s {
        0x00 => "OK",
        0x01 => "INTERNAL_ERR",
        0x02 => "BAD_OP",
        0x03 => "BAD_PARAM",
        0x04 => "BAD_SYS_STATE",
        0x05 => "BAD_RESOURCE",
        0x06 => "RESOURCE_BUSY",
        0x08 => "EXCEED_LIM",
        0x09 => "BAD_RES_STATE",
        0x0a => "BAD_INDEX",
        0x0f => "NO_RESOURCES",
        0x10 => "BAD_RESOURCE_STATE",
        0x40 => "BAD_SIZE",
        0x50 => "BAD_INPUT_LEN",
        0x51 => "BAD_OUTPUT_LEN",
        _ => "?",
    }
}

/// Health syndrome (PRM Table 8, 1010h 31:24).
pub fn health_name(s: u8) -> &'static str {
    match s {
        0x0 => "none",
        0x1 => "FW_INTERNAL_ERR",
        0x7 => "DEAD_IRISC",
        0x8 => "HW_FATAL_ERR",
        0x9 => "FW_CRC_ERR",
        0xa => "ICM_FETCH_PCI_ERR",
        0xb => "ICM_PAGE_ERR",
        0xc => "ASYNCHRONOUS_EQ_BUF_OVERRUN",
        0xd => "EQ_IN_ERR",
        0xe => "EQ_INV",
        0xf => "FFSER_ERR",
        0x10 => "HIGH_TEMP_ERR",
        _ => "?",
    }
}

/// Send WQEs (docs/spec/datapath.md 4; PRM 7.4.4.1, Tables 25–28, 38).
pub mod wqe {
    use super::put;

    /// Send WQE basic block (PRM 7.4.1.1).
    pub const WQEBB: usize = 64;
    /// Largest WQE built: 2 WQEBBs.
    pub const MAX: usize = 2 * WQEBB;
    /// Bytes inlined in the Ethernet segment, at most: what fits in a
    /// 2-WQEBB WQE beside the control, Ethernet and pointer segments
    /// (2 + 5 octowords). Enough for the L2, IP and TCP/UDP headers of an
    /// ordinary frame, so every `min_wqe_inline_mode` up to TCP/UDP is met.
    pub const INLINE_MAX: usize = 2 + 5 * 16;
    pub const OPCODE_SEND: u32 = 0x0a;
    /// Ctrl 08h bits 3:2: CQE on every completion.
    const CE_ALWAYS: u32 = 0b10;

    /// Request the IPv4 and transport checksums in an ordinary SEND.
    /// No segmentation, the MSS and reserved fields stay zero.
    pub fn tcp_checksum(w: &mut [u8; MAX]) {
        put(w, 0x14, 31, 30, 3);
    }

    /// Build the send WQE for `frame` at WQE index `index` of SQ `sqn` into
    /// `w`: the first `INLINE_MAX` bytes (or the whole frame) inline, the
    /// rest by pointer at `addr + inlined` with `lkey`. Returns the WQE's
    /// size in WQEBBs. `w` is zeroed first.
    pub fn send(w: &mut [u8; MAX], index: u16, sqn: u32, frame: &[u8], lkey: u32, addr: u64) -> usize {
        *w = [0; MAX];
        let n = frame.len().min(INLINE_MAX);
        // Ethernet segment at 10h: inline_header_size 0Ch 25:16, then the
        // inline bytes from segment byte 0Eh on.
        put(w, 0x1c, 25, 16, n as u32);
        w[0x1e..0x1e + n].copy_from_slice(&frame[..n]);
        let eth_octowords = 1 + n.saturating_sub(2).div_ceil(16);
        let mut ds = 1 + eth_octowords;
        let rest = frame.len() - n;
        if rest > 0 {
            let at = 16 * ds;
            put(w, at, 30, 0, rest as u32);
            put(w, at + 4, 31, 0, lkey);
            super::put64(w, at + 8, addr + n as u64);
            ds += 1;
        }
        // Control segment at 00h.
        put(w, 0x00, 23, 8, u32::from(index));
        put(w, 0x00, 7, 0, OPCODE_SEND);
        put(w, 0x04, 31, 8, sqn);
        put(w, 0x04, 5, 0, ds as u32);
        put(w, 0x08, 3, 2, CE_ALWAYS);
        ds.div_ceil(4)
    }
}

/// Read-only snapshots. Offsets include the command header. PPCNT has a
/// further eight-byte register header before the RFC 2863 counters.
pub mod counters {
    use super::{header, op, put};

    pub fn port_request() -> [u8; 0x110] {
        let mut i = [0; 0x110];
        header(&mut i, op::ACCESS_REG, 1);
        put(&mut i, 8, 15, 0, 0x5008);
        put(&mut i, 0x10, 23, 16, 1); // PF's local port
        put(&mut i, 0x10, 5, 0, 1); // RFC 2863
        i
    }

    pub fn queue_request(id: u8) -> [u8; 32] {
        let mut i = [0; 32];
        header(&mut i, op::QUERY_Q_COUNTER, 0);
        i[0x1f] = id;
        i
    }

    pub fn out_of_buffer(o: &[u8; 256]) -> u32 {
        u32::from_be_bytes(o[0x30..0x34].try_into().unwrap())
    }

    pub struct Port {
        pub rx_unicast: u64,
        pub rx_discards: u64,
        pub rx_errors: u64,
        pub tx_unicast: u64,
        pub tx_discards: u64,
        pub tx_errors: u64,
    }

    pub fn port(o: &[u8; 0x110]) -> Port {
        let value = |n: usize| {
            let at = 0x18 + 8 * n;
            u64::from_be_bytes(o[at..at + 8].try_into().unwrap())
        };
        Port {
            rx_unicast: value(1), rx_discards: value(2), rx_errors: value(3),
            tx_unicast: value(6), tx_discards: value(7), tx_errors: value(8),
        }
    }
}

/// CQE and EQE fields (docs/spec/datapath.md 8, 9; PRM Tables 67, 77).
pub mod cqe {
    pub const SIZE: usize = 64;
    /// Byte 3Fh: opcode 7:4, cqe_format 3:2, se 1, owner 0.
    pub const OP_OWN: usize = 0x3f;
    /// The value every CQE starts with: opcode invalid (0xF), owner HW (1).
    pub const INIT: u8 = 0xf1;
    pub const OP_REQ: u8 = 0x0;
    pub const OP_RESP_SEND: u8 = 0x2;
    pub const OP_INVALID: u8 = 0xf;
    pub const BYTE_CNT: usize = 0x2c;
    pub const HEADERS: usize = 0x1c;
    pub const LRO_COUNT: usize = 0x20;

    /// PRM table 68. Only ordinary untagged, unfragmented IPv4 TCP
    /// packets, with all three checksum/parser indications successful.
    pub fn tcp_verified(headers: u32, lro: u8, op_own: u8) -> bool {
        const OK: u32 = 7 << 24;
        const FRAGMENT: u32 = 1 << 23;
        const OPTS_OR_VLAN: u32 = 3 << 16;
        headers & (OK | FRAGMENT | OPTS_OR_VLAN) == OK
            && (headers >> 18) & 3 == 2 && matches!((headers >> 20) & 7, 1 | 3 | 4)
            && lro == 0 && op_own & 0x0c == 0
    }
    /// 3Ch 31:16.
    pub const WQE_COUNTER: usize = 0x3c;
    /// Error CQE 34h: vendor syndrome 15:8, syndrome 7:0.
    pub const ERR_SYNDROME: usize = 0x37;
    pub const ERR_VENDOR: usize = 0x36;

    /// Is the entry the consumer counter `cc` points at software's?
    /// (PRM 7.12.3.1: owner equals the counter's wrap bit; an invalid
    /// opcode is never software's.)
    pub fn ready(op_own: u8, cc: u32, log_size: u32) -> bool {
        let owner = u32::from(op_own & 1);
        owner == (cc >> log_size) & 1 && op_own >> 4 != OP_INVALID
    }

    /// The same for an EQE, which has no opcode (PRM 7.13.2.1).
    pub fn eqe_ready(owner_byte: u8, cc: u32, log_size: u32) -> bool {
        u32::from(owner_byte & 1) == (cc >> log_size) & 1
    }
}

/// Indirect TIR for plain IPv4 TCP. Entry zero precedes the permanent
/// direct catch-all at one. All offsets are from the command header.
pub mod rss {
    use super::{header, op, put, put32};

    pub const LANES: usize = 4;
    pub const KEY: usize = 40;

    pub fn rqt(queues: [u32; LANES]) -> [u8; 0x110 + LANES * 4] {
        let mut i = [0; 0x110 + LANES * 4];
        header(&mut i, op::CREATE_RQT, 0);
        put(&mut i, 0x34, 15, 0, LANES as u32);
        put(&mut i, 0x38, 15, 0, LANES as u32);
        for (index, rq) in queues.into_iter().enumerate() {
            put(&mut i, 0x110 + index * 4, 23, 0, rq);
        }
        i
    }

    pub fn tir(td: u32, table: u32, key: &[u8; KEY]) -> [u8; 0x110] {
        let mut i = [0; 0x110];
        header(&mut i, op::CREATE_TIR, 0);
        put(&mut i, 0x24, 31, 28, 1); // Indirect
        put(&mut i, 0x40, 23, 0, table);
        put(&mut i, 0x44, 31, 28, 2); // Toeplitz
        put(&mut i, 0x44, 23, 0, td);
        i[0x48..0x70].copy_from_slice(key);
        put32(&mut i, 0x70, 0xf); // IPv4 TCP, both addresses and ports
        i
    }

    /// Keep a full four-tuple hash. With four queues, the last two
    /// bits of either port select all lanes in an aligned group of
    /// four connections. Distinct permutations avoid cancellation
    /// if both ports advance. All other key bits retain their entropy.
    pub fn balanced(td: u32, table: u32, mut key: [u8; KEY]) -> [u8; 0x110] {
        // Input bits 78/79 and 94/95 use key bits 108..110 and
        // 124..126 for the two low bits of the Toeplitz result.
        key[13] = (key[13] & !0x0e) | 0x06;
        key[15] = (key[15] & !0x0e) | 0x0a;
        tir(td, table, &key)
    }

    /// Test mode for parallel listeners on a private link. Select only
    /// one TCP port. Repeating the same 16 bits keeps the
    /// low two hash bits independent of the other port and of alignment
    /// within a 32-bit tuple word. A block of four ports uses all lanes.
    pub fn ports(td: u32, table: u32, source: bool) -> [u8; 0x110] {
        let mut key = [0; KEY];
        for pair in key.chunks_exact_mut(2) { pair[1] = 4; }
        let mut i = tir(td, table, &key);
        put32(&mut i, 0x70, if source { 1 << 2 } else { 1 << 3 });
        i
    }

    /// Private link, many connections between one client and one
    /// listener. The IPv4 addresses still contribute a per-NIC offset.
    /// In the four-tuple the two ports start at input bits 64 and 80.
    /// For input bit i the two RQT index bits use key bits i+30 and
    /// i+31 (MSB first). Set only bits 109 and 125 in that range.
    /// A varying port then contributes its low two bits in reverse
    /// order, including for the return traffic. Both ports advancing
    /// together can cancel. Use the single-port selector in that case.
    pub fn service(td: u32, table: u32, mut key: [u8; KEY]) -> [u8; 0x110] {
        key[11] &= 0xfc;
        key[12..].fill(0);
        key[13] = 4;
        key[15] = 4;
        tir(td, table, &key)
    }

    pub fn group(ft: u32) -> [u8; 0x400] {
        let mut i = [0; 0x400];
        header(&mut i, op::CREATE_FLOW_GROUP, 0);
        put(&mut i, 0x14, 23, 0, ft);
        put(&mut i, 0x3c, 7, 0, 1);
        put(&mut i, 0x44, 15, 0, 0xffff); // EtherType
        put(&mut i, 0x50, 31, 24, 0xff); // IP protocol
        i
    }

    pub fn enable(ft: u32, group: u32, tir: u32) -> [u8; 0x348] {
        let mut i = [0; 0x348];
        header(&mut i, op::SET_FLOW_TABLE_ENTRY, 0);
        put(&mut i, 0x14, 23, 0, ft);
        put32(&mut i, 0x44, group);
        put32(&mut i, 0x4c, 4); // Forward to one TIR
        put32(&mut i, 0x50, 1);
        put(&mut i, 0x84, 15, 0, 0x0800);
        put(&mut i, 0x90, 31, 24, 6);
        put(&mut i, 0x340, 31, 24, 2);
        put(&mut i, 0x340, 23, 0, tir);
        i
    }

    pub fn disable(ft: u32) -> [u8; 0x40] {
        let mut i = [0; 0x40];
        header(&mut i, op::DELETE_FLOW_TABLE_ENTRY, 0);
        put(&mut i, 0x14, 23, 0, ft);
        i
    }
}

/// RQ producer and CQ consumer both count individual packets. A CQE's
/// WQE counter is the low 16 bits of its ordinal, even when less than
/// a whole ring is posted. Never withdraw credits from a live device.
pub mod refill {
    pub const NORMAL_LOG: u32 = 10;
    pub const DEEP_LOG: u32 = 12;
    pub const NORMAL: usize = 1 << NORMAL_LOG;
    pub const DEEP: usize = 1 << DEEP_LOG;
    pub const BATCH: usize = 64;
    pub const MAX_BATCHES: usize = 4;

    pub fn target(value: &str, capacity: usize) -> Option<usize> {
        let n = match value {
            "1024" => NORMAL,
            "2048" => 2048,
            "4096" => DEEP,
            _ => return None,
        };
        (n <= capacity).then_some(n)
    }

    /// The difference fits in 16 bits. On a decrease leave the doorbell
    /// alone until enough completions have retired the excess credits.
    pub fn producer(pc: u16, cc: u32, target: usize) -> u16 {
        let outstanding = pc.wrapping_sub(cc as u16);
        if outstanding < target as u16 {
            (cc as u16).wrapping_add(target as u16)
        } else {
            pc
        }
    }

    pub fn slot(counter: u32, capacity: usize) -> usize {
        (counter as usize) & (capacity - 1)
    }
}

/// A gather list for one hardware TCP segmentation request. The input
/// segments already own their bytes and have TCP sequence state. The NIC
/// only repeats the inline header and divides the gathered bytes at MSS.
/// The first two segments fit in two blocks, eight fit in four.
pub mod lso {
    use super::{get, put, put64, wqe};

    pub const MAX: usize = 4 * wqe::WQEBB;
    pub const HEADER: usize = 14 + 20 + 20;
    pub const LIMIT: usize = 8;
    const BASE: usize = (0x1e + HEADER).div_ceil(16);
    const OPCODE: u32 = 0x0e;

    pub fn blocks(n: usize) -> usize { (BASE + n).div_ceil(4) }
    const _: () = assert!((BASE + LIMIT) * 16 <= MAX);

    /// General and Ethernet entries after the QUERY_HCA_CAP header.
    /// Cap at the local descriptor size and require both checksum engines.
    pub fn limits(general: &[u8], ethernet: &[u8]) -> (usize, usize) {
        let log = get(ethernet, 0, 20, 16);
        let wqe_bytes = get(general, 0x50, 15, 0) as usize;
        if log == 0 || get(ethernet, 0, 31, 31) == 0 || wqe_bytes < wqe::MAX {
            return (0, 0);
        }
        let blocks = wqe_bytes.min(MAX) / wqe::WQEBB;
        ((1usize << log).min(LIMIT * 1460), (blocks * 4 - BASE).min(LIMIT))
    }

    fn eligible(b: &[u8]) -> bool {
        (HEADER + 256..=HEADER + 1460).contains(&b.len())
            && b[12..15] == [8, 0, 0x45] && b[23] == 6
            && usize::from(u16::from_be_bytes([b[16], b[17]])) == b.len() - 14
            && b[20..22] == [0, 0] && b[46..48] == [0x50, 0x18]
            && b[50..54] == [0; 4]
    }

    pub struct Run<'a> {
        first: &'a [u8],
        mss: usize,
        next: u32,
        total: usize,
        limit: usize,
        payload_limit: usize,
        n: usize,
    }

    impl<'a> Run<'a> {
        pub fn new(first: &'a [u8], limit: usize, payload_limit: usize, room: usize) -> Option<Self> {
            let limit = limit.min(LIMIT).min(room.saturating_mul(4).saturating_sub(BASE));
            if limit < 2 || !eligible(first) { return None; }
            let mss = first.len() - HEADER;
            if mss + 256 > payload_limit { return None; }
            let next = u32::from_be_bytes(first[38..42].try_into().unwrap()).wrapping_add(mss as u32);
            Some(Self { first, mss, next, total: mss, limit, payload_limit, n: 1 })
        }

        /// Only IP length and checksum and the TCP sequence may differ.
        /// A short tail closes the run. Never cross an ACK/window change.
        pub fn accepts(&self, b: &[u8]) -> bool {
            self.n < self.limit && self.total == self.n * self.mss && eligible(b)
                && b.len() <= self.first.len() && self.total + b.len() - HEADER <= self.payload_limit
                && b[..16] == self.first[..16] && b[18..24] == self.first[18..24]
                && b[26..38] == self.first[26..38] && b[42..54] == self.first[42..54]
                && b[38..42] == self.next.to_be_bytes()
        }

        fn pointer(w: &mut [u8; MAX], n: usize, len: usize, lkey: u32, addr: u64) {
            let at = (BASE + n) * 16;
            put(w, at, 31, 0, len as u32);
            put(w, at + 4, 31, 0, lkey);
            put64(w, at + 8, addr);
        }

        /// Called for exactly the frame just checked by accepts().
        pub fn add(&mut self, w: &mut [u8; MAX], len: usize, lkey: u32, addr: u64) {
            self.add_payload(w, len - HEADER, lkey, addr + HEADER as u64);
        }

        // TCP already chose the MSS and bounded the whole request.
        pub fn add_payload(&mut self, w: &mut [u8; MAX], size: usize, lkey: u32, addr: u64) {
            assert!(self.n < self.limit && self.total == self.n * self.mss);
            assert!((1..=self.mss).contains(&size) && self.total + size <= self.payload_limit);
            Self::pointer(w, self.n, size, lkey, addr);
            self.total += size;
            self.next = self.next.wrapping_add(size as u32);
            self.n += 1;
        }

        /// 'w' starts zeroed. The gathered segments remain owned by the
        /// SQ until its single CQE carrying this WQE's first block index.
        pub fn finish(self, w: &mut [u8; MAX], index: u16, sqn: u32, lkey: u32, addr: u64) -> usize {
            assert!(self.n >= 2 && self.n <= self.limit);
            let ds = BASE + self.n;
            put(w, 0, 23, 8, u32::from(index));
            put(w, 0, 7, 0, OPCODE);
            put(w, 4, 31, 8, sqn);
            put(w, 4, 5, 0, ds as u32);
            put(w, 8, 3, 2, 2);
            put(w, 0x14, 31, 30, 3);
            put(w, 0x14, 13, 0, self.mss as u32);
            put(w, 0x1c, 25, 16, HEADER as u32);
            let header = &mut w[0x1e..0x1e + HEADER];
            header.copy_from_slice(&self.first[..HEADER]);
            header[16..18].copy_from_slice(&((self.total + 40) as u16).to_be_bytes());
            header[24..26].fill(0);
            Self::pointer(w, 0, self.mss, lkey, addr + HEADER as u64);
            ds.div_ceil(4)
        }
    }
}
