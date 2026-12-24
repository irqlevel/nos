//! The last 112 bytes of a bootctl-capable x86 kernel are outside its
//! ELF segments. A digest covers the image and the first 80 footer bytes.
//! This detects accidental damage. It does not authenticate a publisher.
use super::{Result, SLOT_BYTES, le16, le32};

pub const HEADER: usize = 32768;
pub const FOOTER: usize = 112;
const BAD: &str = "invalid x86_64 Multiboot2 ELF";

fn le64(b: &[u8], at: usize) -> u64 {
    u64::from(le32(b, at)) | (u64::from(le32(b, at + 4)) << 32)
}

pub fn validate(b: &[u8], size: usize, tail: &[u8], abi: &[u8]) -> Result<()> {
    if !(HEADER + FOOTER..=SLOT_BYTES).contains(&size) || b.len() != HEADER
        || tail.len() != FOOTER || &tail[..8] != b"NOSBOOT1"
        || le64(tail, 72) != (size - FOOTER) as u64 {
        return Err("missing or invalid bootctl image footer");
    }
    if abi.len() != 64 || abi != &tail[8..72] { return Err("module ABI mismatch"); }
    if &b[..7] != b"\x7fELF\x02\x01\x01" || le16(b, 16) != 2 || le16(b, 18) != 62
        || le32(b, 20) != 1 || le16(b, 52) != 64 || le16(b, 54) != 56 || le64(b, 32) != 64 {
        return Err(BAD);
    }
    let entry = le64(b, 24);
    let count = usize::from(le16(b, 56));
    if !(1..=128).contains(&count) { return Err(BAD); }
    let mut executable = false;
    let mut trampoline = false;
    for ph in b[64..64 + count * 56].chunks_exact(56) {
        if le32(ph, 0) != 1 { continue; }
        let bytes = le64(ph, 32);
        let mem = le64(ph, 40);
        let start = le64(ph, 24);
        if bytes > mem || le64(ph, 8).checked_add(bytes).ok_or(BAD)? > (size - FOOTER) as u64
            || start.checked_add(mem).ok_or(BAD)? > 1 << 32 { return Err(BAD); }
        // Start32 runs before paging, in the low trampoline segment.
        trampoline |= (start..start + bytes).contains(&entry);
        executable |= le32(ph, 4) & 1 != 0 && bytes != 0;
    }
    if !trampoline || !executable { return Err(BAD); }
    for i in (0..=HEADER - 16).step_by(8) {
        let magic = le32(b, i);
        if magic != 0xe85250d6 { continue; }
        let len = le32(b, i + 8);
        if le32(b, i + 4) != 0 || !(24..=HEADER - i).contains(&(len as usize))
            || magic.wrapping_add(len).wrapping_add(le32(b, i + 12)) != 0 {
            return Err(BAD);
        }
        let end = i + len as usize;
        if le16(b, end - 8) != 0 || le32(b, end - 4) != 8 { return Err(BAD); }
        return Ok(());
    }
    Err(BAD)
}
