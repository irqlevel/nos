//! Linux classic internal write-intent bitmap v4 (md-bitmap.h).
//! The first bit after the 256-byte header covers logical sector zero.
use super::{wide, word, Member, Result, BYTES, MAP_START, SECTOR};

pub const HEADER: usize = 256;
const MAGIC: u32 = 0x6d746962;
const VERSION: u32 = 4;
pub const MAX_BYTES: usize = 256 * 1024;

#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Layout {
    pub chunk: u64, // sectors
    pub bytes: usize,
}

impl Layout {
    fn new(member: &Member, chunk_bytes: u32) -> Result<Self> {
        if chunk_bytes < BYTES as u32 || !chunk_bytes.is_power_of_two() {
            return Err("invalid MD bitmap chunk");
        }
        let chunk = u64::from(chunk_bytes) / SECTOR as u64;
        let bits = member.capacity.div_ceil(chunk);
        let bytes = (HEADER as u64 + bits.div_ceil(8)).next_multiple_of(BYTES as u64);
        if bytes > MAX_BYTES as u64 || !member.map_end.is_some_and(|end| MAP_START + bytes / SECTOR as u64 <= end) {
            return Err("MD bitmap too large or overlaps data");
        }
        Ok(Self { chunk, bytes: bytes as usize })
    }

    pub fn read(header: &[u8], member: &Member) -> Result<Self> {
        if header.len() < HEADER || word(header, 0) != MAGIC || word(header, 4) != VERSION
            || header[8..24] != member.id || wide(header, 40) != member.capacity
            || word(header, 48) != 0 || word(header, 60) != 0 || word(header, 68) != 0 {
            return Err("invalid or unsupported internal MD bitmap");
        }
        let events = wide(header, 24);
        if events < member.events || events > member.events.saturating_add(1)
            || wide(header, 32) > events {
            return Err("stale MD bitmap events");
        }
        let layout = Self::new(member, word(header, 52))?;
        let reserved = u64::from(word(header, 64));
        if reserved > 0 && (reserved * (SECTOR as u64) < layout.bytes as u64
            || MAP_START + reserved > member.map_end.unwrap()) {
            return Err("invalid MD bitmap reservation");
        }
        Ok(layout)
    }

    pub fn create(header: &mut [u8], member: &Member) -> Result<Self> {
        if header.len() < HEADER { return Err("short MD bitmap header"); }
        let mut size = 1024 * 1024u32;
        let layout = loop {
            if let Ok(layout) = Self::new(member, size) { break layout; }
            size = size.checked_mul(2).ok_or("cannot fit MD bitmap")?;
        };
        header[..HEADER].fill(0);
        header[0..4].copy_from_slice(&MAGIC.to_le_bytes());
        header[4..8].copy_from_slice(&VERSION.to_le_bytes());
        header[8..24].copy_from_slice(&member.id);
        header[24..32].copy_from_slice(&member.events.to_le_bytes());
        header[40..48].copy_from_slice(&member.capacity.to_le_bytes());
        header[52..56].copy_from_slice(&size.to_le_bytes());
        header[56] = 5;
        Ok(layout)
    }

    pub fn position(&self, sector: u64) -> (usize, u8) {
        let bit = sector / self.chunk;
        (HEADER + (bit / 8) as usize, 1 << (bit % 8))
    }
}
