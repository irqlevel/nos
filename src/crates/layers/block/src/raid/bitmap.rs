//! Classic MD bitmap v4. One little-endian bit per chunk. A set bit
//! permits a write to either disk. It says nothing about allocation.
//! The array mutex orders intent, data, barriers and event transitions.
use alloc::vec::Vec;
use mdraid::{bitmap::{Layout, HEADER, MAX_BYTES}, MAP_START};
use super::{Drive, Result, State, BYTES, SECTOR};

pub(super) struct Map {
    pub layout: Layout,
    bytes: Vec<u8>,
    // At most one bit per bitmap sector, preallocated before publication.
    pending: [u64; MAX_BYTES / SECTOR / 64],
}

impl Drive {
    pub(super) fn format_map(&mut self) -> Result<()> {
        let mut page = kcore::dma::DmaBuffer::new(1).ok_or("no bitmap buffer")?;
        let data = &mut page.as_mut_slice()[..BYTES];
        data.fill(0);
        let layout = Layout::create(data, &self.record)?;
        for off in (0..layout.bytes).step_by(BYTES) {
            if !self.port.write(MAP_START + (off / SECTOR) as u64, data, false) {
                return Err("cannot initialize MD bitmap");
            }
            data[..HEADER].fill(0);
        }
        if !self.port.flush() { return Err("cannot flush MD bitmap"); }
        Ok(())
    }
}

impl Map {
    pub(super) fn load(drives: &mut [Option<Drive>; 2]) -> Result<Self> {
        let mut active = drives.iter_mut().flatten().filter(|d| d.active);
        let src = active.next().ok_or("missing bitmap source")?;
        let mut peer = active.next();
        let mut scratch = kcore::dma::DmaBuffer::new(1).ok_or("no bitmap buffer")?;
        let buf = &mut scratch.as_mut_slice()[..BYTES];
        if !src.port.read(MAP_START, buf) { return Err("cannot read bitmap"); }
        let layout = Layout::read(buf, &src.record)?;
        let mut bytes = Vec::new();
        bytes.try_reserve_exact(layout.bytes).map_err(|_| "no MD bitmap memory")?;
        bytes.resize(layout.bytes, 0);
        bytes[..BYTES].copy_from_slice(buf);
        for (i, dst) in bytes.chunks_mut(BYTES).enumerate() {
            let at = MAP_START + (i * BYTES / SECTOR) as u64;
            if i != 0 && !src.port.read(at, dst) { return Err("cannot read bitmap"); }
            if let Some(other) = &mut peer {
                if !other.port.read(at, buf) { return Err("cannot read peer bitmap"); }
                if i == 0 && Layout::read(buf, &other.record)? != layout {
                    return Err("incompatible MD bitmaps");
                }
                // A reset may split a pair of set or clear operations.
                let start = if i == 0 { HEADER } else { 0 };
                for (a, b) in dst[start..].iter_mut().zip(&buf[start..]) { *a |= b; }
            }
        }
        let mut pending = [0; MAX_BYTES / SECTOR / 64];
        for (i, page) in bytes.chunks(SECTOR).enumerate() {
            let start = if i == 0 { HEADER } else { 0 };
            if page[start..].iter().any(|b| *b != 0) { pending[i / 64] |= 1 << (i % 64); }
        }
        let mut map = Self { bytes, layout, pending };
        if peer.is_some() && pending.iter().any(|&mask| mask != 0) {
            // Linux can leave a clean pair with outstanding bits and an
            // older re-add watermark. Publish the watermark in sector 0
            // before clearing any later sector. This is only staged here:
            // a dirty pair must pass comparison and boot authorization.
            map.advance(src.record.events, false);
            map.pending[0] |= 1;
        }
        Ok(map)
    }

    /// Count only bits covering the volume. The MD storage area is page
    /// padded and the last marked chunk may extend past the last sector.
    pub(super) fn marked_sectors(&self, capacity: u64) -> u64 {
        let chunk = self.layout.chunk;
        let full = capacity / chunk;
        let bytes = (full / 8) as usize;
        let bits = &self.bytes[HEADER..];
        let mut count: u64 = bits[..bytes].iter().map(|b| u64::from(b.count_ones())).sum();
        if full % 8 != 0 {
            let mask = (1u8 << (full % 8)) - 1;
            count += u64::from((bits[bytes] & mask).count_ones());
        }
        let tail = capacity % chunk;
        count * chunk + if tail != 0 && self.needs_compare(capacity - tail) { tail } else { 0 }
    }

    pub(super) fn needs_compare(&self, sector: u64) -> bool {
        let (byte, bit) = self.layout.position(sector);
        self.bytes[byte] & bit != 0
    }

    // MD writes the bitmap event before the matching array event.
    // While degraded, keep both the bits and the last clearing watermark.
    pub(super) fn advance(&mut self, events: u64, degraded: bool) {
        self.bytes[24..32].copy_from_slice(&events.to_le_bytes());
        if !degraded { self.bytes[32..40].copy_from_slice(&events.to_le_bytes()); }
    }

    pub(super) fn stamp(&self, drive: &mut Drive) -> bool {
        drive.port.write(MAP_START, &self.bytes[..SECTOR], true)
    }

    pub(super) fn copy_to(&self, target: &mut Drive) -> Result<()> {
        if !target.record.map_end.is_some_and(|end| MAP_START + (self.bytes.len() / SECTOR) as u64 <= end) {
            return Err("no space for recovery bitmap");
        }
        for (i, part) in self.bytes.chunks(BYTES).enumerate() {
            if !target.port.write(MAP_START + (i * BYTES / SECTOR) as u64, part, false) {
                return Err("cannot write recovery bitmap");
            }
        }
        Ok(())
    }
}

impl State {
    // Direct submissions cannot sleep. The first write after a barrier
    // must use the ordered path to make the intent durable.
    pub(super) fn mapped(&self, sector: u64, len: usize, write: bool) -> bool {
        let Some(map) = &self.map else { return true };
        let chunk = map.layout.chunk;
        let end = sector + (len / SECTOR) as u64;
        !write || (sector / chunk..end.div_ceil(chunk)).all(|r| map.needs_compare(r * chunk))
    }

    fn save_page(&mut self, index: usize) -> bool {
        let mut data = [0; SECTOR];
        data.copy_from_slice(&self.map.as_ref().unwrap().bytes[index * SECTOR..(index + 1) * SECTOR]);
        self.mirror(false, |d| d.port.write(MAP_START + index as u64, &data, true))
    }

    pub(super) fn intent(&mut self, sector: u64, len: usize) -> bool {
        let Some(map) = &self.map else { return true };
        let chunk = map.layout.chunk;
        let end = sector + (len / SECTOR) as u64;
        let mut changed = None;
        for r in sector / chunk..end.div_ceil(chunk) {
            let map = self.map.as_mut().unwrap();
            let (byte, bit) = map.layout.position(r * chunk);
            if map.bytes[byte] & bit == 0 {
                let index = byte / SECTOR;
                map.bytes[byte] |= bit;
                map.pending[index / 64] |= 1 << (index % 64);
                if let Some(prev) = changed.replace(index) {
                    if prev != index && !self.save_page(prev) { return false; }
                }
            }
        }
        changed.is_none_or(|i| self.save_page(i))
    }

    /// The caller drained the pipeline and flushed both members, or
    /// compared the union at startup and authorized root writes.
    pub(super) fn clear_map(&mut self) -> bool {
        if !self.writable || self.active() != 2 || self.map.is_none() { return true; }
        for group in 0..MAX_BYTES / SECTOR / 64 {
            loop {
                let map = self.map.as_mut().unwrap();
                let mask = map.pending[group];
                if mask == 0 { break; }
                map.pending[group] &= mask - 1;
                let index = group * 64 + mask.trailing_zeros() as usize;
                map.bytes[(index * SECTOR).max(HEADER)..(index + 1) * SECTOR].fill(0);
                if !self.save_page(index) { return false; }
                if self.active() != 2 { return true; }
            }
        }
        true
    }
}
