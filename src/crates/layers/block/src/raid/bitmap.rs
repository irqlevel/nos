//! NOS1 has two bits per 64 KiB region. A hole (00) reads as zeros,
//! 01 is initialized, 11 also requires comparison after a crash. Never
//! release a write to initialized media before publishing its intent.
//! First writes may fill holes privately, then publish the whole region
//! only after both data copies are stable.
use alloc::vec::Vec;
use crc::crc32::update;
use kcore::dma::DmaBuffer;
use mdraid::{map_sectors, Id, MAP_START, PER_PAGE, REGION};
use super::{Drive, Result, State, BYTES, SECTOR};

const HEADER: usize = 32;
const CLEAN: u8 = 0x55;
const DIRTY: u8 = 0xaa;
const REGION_BYTES: usize = REGION as usize * SECTOR;
static ZEROS: [u8; REGION_BYTES] = [0; REGION_BYTES];

// The kernel heap has a 512 KiB allocation limit. Each segment holds
// 32 KiB of map sectors and one bit per sector awaiting a barrier.
const PAGES: usize = u64::BITS as usize;
struct Segment {
    bytes: Vec<u8>,
    pending: u64,
}

pub(super) struct Map {
    segments: Vec<Segment>,
}

fn seal(page: &mut [u8]) {
    let crc = update(0, &page[4..]);
    page[..4].copy_from_slice(&crc.to_le_bytes());
}

fn validate(page: &[u8], id: Id, index: usize) -> Result<()> {
    if page[..4] != update(0, &page[4..]).to_le_bytes() || page[4..8] != *b"MAP1"
        || page[8..24] != id || page[24..32] != (index as u64).to_le_bytes()
        || page[HEADER..].iter().any(|b| (b >> 1) & !b & CLEAN != 0) {
        return Err("invalid nos mirror bitmap");
    }
    Ok(())
}

fn dirty(page: &[u8]) -> bool {
    page[HEADER..].iter().any(|b| b & DIRTY != 0)
}

fn location(sector: u64) -> (usize, usize, u32) {
    let region = sector / REGION;
    let page = (region / PER_PAGE) as usize;
    let bit = (region % PER_PAGE) as usize * 2;
    (page, (page % PAGES) * SECTOR + HEADER + bit / 8, (bit % 8) as u32)
}

impl Drive {
    pub(super) fn format_map(&mut self) -> Result<()> {
        let mut page = [0u8; SECTOR];
        page[4..8].copy_from_slice(b"MAP1");
        page[8..24].copy_from_slice(&self.record.id);
        for i in 0..map_sectors(self.record.capacity) {
            page[24..32].copy_from_slice(&i.to_le_bytes());
            seal(&mut page);
            if !self.port.write(MAP_START + i, &page, false) { return Err("cannot initialize mirror map"); }
        }
        if !self.port.flush() { return Err("cannot flush mirror map"); }
        Ok(())
    }
}

impl Map {
    pub(super) fn load(drives: &mut [Option<Drive>; 2], compare: bool) -> Result<Self> {
        let mut active = drives.iter_mut().flatten().filter(|d| d.active);
        let source = active.next().ok_or("no mirror source")?;
        let mut peer = active.next();
        let id = source.record.id;
        let pages = map_sectors(source.record.capacity) as usize;
        let mut segments = Vec::new();
        segments.try_reserve_exact(pages.div_ceil(PAGES)).map_err(|_| "no bitmap index")?;
        let mut scratch = DmaBuffer::new(1).ok_or("no mirror map buffer")?;
        for base in (0..pages).step_by(PAGES) {
            let len = (pages - base).min(PAGES) * SECTOR;
            let mut segment = Segment { bytes: Vec::new(), pending: 0 };
            segment.bytes.try_reserve_exact(len).map_err(|_| "no mirror bitmap memory")?;
            segment.bytes.resize(len, 0);
            segment.load(base, source, &mut peer, &mut scratch, id, compare)?;
            segments.push(segment);
        }
        Ok(Self { segments })
    }

    fn bits(&self, sector: u64) -> u8 {
        let (page, byte, shift) = location(sector);
        (self.segments[page / PAGES].bytes[byte] >> shift) & 3
    }

    pub(super) fn initialized(&self, sector: u64) -> bool { self.bits(sector) != 0 }
    pub(super) fn needs_compare(&self, sector: u64) -> bool { self.bits(sector) == 3 }

    pub(super) fn copy_to(&self, target: &mut Drive) -> Result<()> {
        let mut sector = MAP_START;
        for chunk in self.segments.iter().flat_map(|s| s.bytes.chunks(BYTES)) {
            if !target.port.write(sector, chunk, false) { return Err("cannot copy recovery bitmap"); }
            sector += (chunk.len() / SECTOR) as u64;
        }
        Ok(())
    }

    pub(super) fn check(&self, drives: &mut [Option<Drive>; 2], sector: u64, buf: &mut [u8]) -> bool {
        if sector % (PER_PAGE * REGION) != 0 { return true; }
        let (index, _, _) = location(sector);
        let at = index % PAGES * SECTOR;
        let expected = &self.segments[index / PAGES].bytes[at..at + SECTOR];
        drives.iter_mut().all(|d| d.as_mut().is_some_and(|d| d.active
            && d.port.read(MAP_START + index as u64, &mut buf[..SECTOR]) && buf[..SECTOR] == *expected))
    }
}

impl Segment {
    fn load(&mut self, base: usize, source: &mut Drive, peer: &mut Option<&mut Drive>,
            scratch: &mut DmaBuffer, id: Id, compare: bool) -> Result<()> {
        for (n, chunk) in self.bytes.chunks_mut(BYTES).enumerate() {
            let first = base + n * (BYTES / SECTOR);
            let at = MAP_START + first as u64;
            let other = &mut scratch.as_mut_slice()[..chunk.len()];
            if !source.port.read(at, chunk)
                || peer.as_mut().is_some_and(|p| !p.port.read(at, other)) {
                return Err("cannot read mirror bitmap");
            }
            for (i, page) in chunk.chunks_mut(SECTOR).enumerate() {
                validate(page, id, first + i)?;
                if peer.is_some() {
                    let second = &other[i * SECTOR..(i + 1) * SECTOR];
                    validate(second, id, first + i)?;
                    if page != second {
                        if !compare { return Err("clean mirror bitmaps differ"); }
                        // A first publication can reach just one member.
                        // Both data copies had already been flushed. Never
                        // accept an unexplained hole vs clean disagreement.
                        for (a, &b) in page[HEADER..].iter_mut().zip(&second[HEADER..]) {
                            let union = *a | b;
                            if (*a ^ b) & CLEAN & !(union >> 1) != 0 {
                                return Err("inconsistent mirror allocation");
                            }
                            *a = union;
                        }
                        seal(page);
                    }
                }
                if dirty(page) {
                    if source.record.clean { return Err("dirty bitmap on clean member"); }
                    self.pending |= 1 << (first + i - base);
                }
            }
        }
        Ok(())
    }
}

impl State {
    // The inline path must never block on a map change. The ordered
    // worker handles holes and the first write since the last barrier.
    pub(super) fn mapped(&self, sector: u64, len: usize, write: bool) -> bool {
        let Some(map) = &self.map else { return true };
        let end = sector + (len / SECTOR) as u64;
        (sector / REGION..end.div_ceil(REGION)).all(|r| {
            if write { map.needs_compare(r * REGION) } else { map.initialized(r * REGION) }
        })
    }

    fn save_page(&mut self, index: usize, clean: bool) -> bool {
        let segment = &mut self.map.as_mut().unwrap().segments[index / PAGES];
        let at = index % PAGES * SECTOR;
        let page = &mut segment.bytes[at..at + SECTOR];
        if clean {
            for b in &mut page[HEADER..] { *b &= CLEAN; }
            segment.pending &= !(1 << (index % PAGES));
        }
        seal(page);
        let mut data = [0; SECTOR];
        data.copy_from_slice(page);
        self.mirror(false, |d| d.port.write(MAP_START + index as u64, &data, true))
    }

    pub(super) fn intent(&mut self, sector: u64) -> bool {
        let Some(map) = &mut self.map else { return true };
        if map.needs_compare(sector) { return true; }
        let (index, byte, shift) = location(sector);
        let segment = &mut map.segments[index / PAGES];
        segment.pending |= 1 << (index % PAGES);
        segment.bytes[byte] |= 3 << shift;
        self.save_page(index, false)
    }

    // Root selection reads the union without changing either disk. Once
    // authorized, repair interrupted intent publication before any new
    // data write or clean transition can rely on both copies of the map.
    // Clear only after a data barrier. The target gets a fresh copy at
    // promotion. It cannot serve reads or be mounted before then.
    pub(super) fn sync_map(&mut self, clean: bool) -> bool {
        if !self.writable { return true; }
        let count = self.map.as_ref().map_or(0, |m| m.segments.len());
        for i in 0..count {
            let mut mask = self.map.as_ref().unwrap().segments[i].pending;
            while mask != 0 {
                let index = i * PAGES + mask.trailing_zeros() as usize;
                if !self.save_page(index, clean) { return false; }
                mask &= mask - 1;
            }
        }
        true
    }

    pub(super) fn read_mirror(&mut self, mut sector: u64, mut buf: &mut [u8]) -> bool {
        while !buf.is_empty() {
            let len = if self.map.is_none() { buf.len() } else { portion(sector, buf.len()) };
            let (part, rest) = buf.split_at_mut(len);
            if self.map.as_ref().is_some_and(|m| !m.initialized(sector)) {
                part.fill(0);
            } else if !self.mirror(true, |d| d.port.read(d.record.offset + sector, part)) {
                return false;
            }
            buf = rest;
            sector += (len / SECTOR) as u64;
        }
        true
    }

    pub(super) fn write_mirror(&mut self, mut sector: u64, mut buf: &[u8], fua: bool) -> bool {
        if self.map.is_none() { return self.write_pair(sector, buf, fua); }
        if !self.dirty && !self.persist(false) { return false; }
        while !buf.is_empty() {
            let len = portion(sector, buf.len());
            let (part, rest) = buf.split_at(len);
            if self.map.as_ref().unwrap().initialized(sector) {
                if !self.intent(sector) || !self.write_pair(sector, part, fua) { return false; }
            } else {
                let base = sector / REGION * REGION;
                let prefix = (sector - base) as usize * SECTOR;
                let tail = REGION_BYTES - prefix - len;
                if !self.zero(base, prefix) || !self.write_pair(sector, part, false)
                    || !self.zero(sector + (len / SECTOR) as u64, tail)
                    || !self.flush_data() || !self.intent(sector) { return false; }
            }
            sector += (len / SECTOR) as u64;
            buf = rest;
        }
        true
    }

    fn zero(&mut self, mut sector: u64, len: usize) -> bool {
        for part in ZEROS[..len].chunks(self.transfer_limit()) {
            if !self.write_pair(sector, part, false) { return false; }
            sector += (part.len() / SECTOR) as u64;
        }
        true
    }
}

fn portion(sector: u64, len: usize) -> usize {
    len.min((REGION - sector % REGION) as usize * SECTOR)
}
