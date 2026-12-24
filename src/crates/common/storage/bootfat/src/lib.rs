//! FAT32 access for the preallocated kernel slots on a nos ESP.
//!
//! Only file contents change. Keep the FATs, FSInfo, directory entries,
//! GRUB's installation and the installer kernel out of the write path.
//! Validate both FATs and ownership of every reachable cluster before
//! handing out a writable extent. No recursion on directory depth.
#![no_std]
#![forbid(unsafe_code)]

extern crate alloc;
use alloc::vec::Vec;

pub mod state;
pub mod image;
pub mod release;
pub type Result<T> = core::result::Result<T, &'static str>;
pub const SECTOR: usize = 512;
pub const SLOT_BYTES: usize = 48 * 1024 * 1024;
pub const ENV_BYTES: usize = 1024;
const OOM: &str = "no memory for FAT32";
const BAD: &str = "invalid FAT32 geometry";
const CHAIN: &str = "invalid FAT32 chain";
const MISSING: &str = "no boot slots for this generation, use nos-install update in rescue";

pub trait Device {
    fn sectors(&self) -> u64;
    fn read(&mut self, sector: u64, buf: &mut [u8]) -> Result<()>;
    fn write(&mut self, sector: u64, buf: &[u8]) -> Result<()>;
    fn flush(&mut self) -> Result<()>;
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum File { A, B, Slots, Once }

impl File {
    fn size(self) -> usize {
        match self { Self::A | Self::B => SLOT_BYTES, _ => ENV_BYTES }
    }
}

struct Run { sector: u64, sectors: usize }
#[derive(Default)]
struct Map(Vec<Run>);

impl Map {
    fn add(&mut self, sector: u64, sectors: usize) -> Result<()> {
        if let Some(last) = self.0.last_mut() {
            if last.sector + last.sectors as u64 == sector {
                last.sectors += sectors;
                return Ok(());
            }
        }
        if self.0.len() >= 4096 { return Err("boot file too fragmented"); }
        self.0.try_reserve(1).map_err(|_| OOM)?;
        self.0.push(Run { sector, sectors });
        Ok(())
    }
}

/// A checked map stays bound to its exclusively held ESP.
pub struct Volume<D> {
    dev: D,
    maps: [Map; 4],
    serial: u32,
}

fn le16(b: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([b[at], b[at + 1]])
}
fn le32(b: &[u8], at: usize) -> u32 {
    u32::from(le16(b, at)) | (u32::from(le16(b, at + 2)) << 16)
}

fn zeroes(n: usize) -> Result<Vec<u8>> {
    let mut v = Vec::new();
    v.try_reserve_exact(n).map_err(|_| OOM)?;
    v.resize(n, 0);
    Ok(v)
}

// Keep individual allocations well below the kernel heap ceiling.
const PAGE: usize = 65536;
struct Table {
    bytes: Vec<Vec<u8>>,
    used: Vec<u8>,
    clusters: u32,
    data: u64,
    per: usize,
}

impl Table {
    fn load(dev: &mut dyn Device, b: &[u8; SECTOR]) -> Result<Self> {
        let first = u64::from(le16(b, 14));
        let size = u64::from(le32(b, 36));
        let per = b[13] as usize;
        let end = u64::from(le32(b, 32));
        let data = first + 2 * size;
        if le16(b, 510) != 0xaa55 || le16(b, 11) != 512 || !per.is_power_of_two()
            || first == 0 || b[16] != 2 || le16(b, 17) != 0 || le16(b, 19) != 0
            || le16(b, 22) != 0 || le16(b, 40) != 0 || le16(b, 42) != 0
            || end > dev.sectors() || data >= end || b[66] != 0x29 || &b[71..82] != b"NOS-EFI    " {
            return Err(BAD);
        }
        let count = (end - data) / per as u64;
        if !(65525..=2097150).contains(&count) || size * 128 < count + 2 { return Err(BAD); }
        let len = ((count as usize + 2) * 4).next_multiple_of(SECTOR);
        let mut bytes = Vec::new();
        bytes.try_reserve_exact(len.div_ceil(PAGE)).map_err(|_| OOM)?;
        let mut mirror = zeroes(4096)?;
        for offset in (0..len).step_by(PAGE) {
            let mut chunk = zeroes((len - offset).min(PAGE))?;
            for (i, dst) in chunk.chunks_mut(4096).enumerate() {
                let at = first + (offset / SECTOR + i * 8) as u64;
                dev.read(at, dst)?;
                dev.read(at + size, &mut mirror[..dst.len()])?;
                if dst != &mirror[..dst.len()] { return Err("FAT copies differ"); }
            }
            bytes.push(chunk);
        }
        if le32(&bytes[0], 4) & 0x0fff_ffff != 0x0fff_ffff { return Err("dirty FAT32 volume"); }
        Ok(Self { bytes, used: zeroes((count as usize + 2).div_ceil(8))?,
                  clusters: count as u32, data, per })
    }

    fn take(&mut self, cluster: u32) -> Result<(u64, u32)> {
        if cluster < 2 || cluster - 2 >= self.clusters { return Err(CHAIN); }
        let byte = &mut self.used[cluster as usize / 8];
        let bit = 1u8 << (cluster % 8);
        if *byte & bit != 0 { return Err("cycle or cross-linked FAT clusters"); }
        *byte |= bit;
        let offset = cluster as usize * 4;
        let next = le32(&self.bytes[offset / PAGE], offset % PAGE) & 0x0fff_ffff;
        Ok((self.data + u64::from(cluster - 2) * self.per as u64,
            if next >= 0x0fff_fff8 { 0 } else if next < 2 { return Err(CHAIN); } else { next }))
    }

    fn file(&mut self, mut cluster: u32, size: usize, mut map: Option<&mut Map>) -> Result<()> {
        let mut left = size.div_ceil(SECTOR);
        while left > 0 {
            let (sector, next) = self.take(cluster)?;
            let n = left.min(self.per);
            if let Some(m) = &mut map { m.add(sector, n)?; }
            left -= n;
            cluster = next;
        }
        if cluster != 0 { return Err(CHAIN); }
        Ok(())
    }
}

fn short(name: &[u8], component: &[u8]) -> bool {
    name[..component.len()].eq_ignore_ascii_case(component)
        && name[component.len()..].iter().all(|&b| b == b' ')
}

impl<D: Device> Volume<D> {
    pub fn open(mut dev: D, generation: &[u8; 16]) -> Result<Self> {
        if !generation.iter().all(u8::is_ascii_hexdigit) { return Err("bad generation"); }
        let mut sector = [0; SECTOR];
        dev.read(0, &mut sector)?;
        let mut table = Table::load(&mut dev, &sector)?;
        let mut maps: [Map; 4] = Default::default();
        let serial = le32(&sector, 67);
        let mut dirs = Vec::new();
        dirs.try_reserve(1).map_err(|_| OOM)?;
        dirs.push((le32(&sector, 44), 0usize));
        // The installer uses only 8.3 names in this subtree. Do not follow
        // an alias of a long name as a component of the writable path.
        let path: [&[u8]; 3] = [b"NOSCTL", &generation[..8], &generation[8..]];
        let mut seen = [false; 3];
        let mut budget = 16384usize;
        while let Some((mut cluster, depth)) = dirs.pop() {
            let mut end = false;
            let mut long = false;
            while cluster != 0 {
                let (base, next) = table.take(cluster)?;
                cluster = next;
                for i in 0..table.per {
                    if end { break; }
                    budget = budget.checked_sub(1).ok_or("too many FAT directory sectors")?;
                    dev.read(base + i as u64, &mut sector)?;
                    for e in sector.chunks_exact(32) {
                        if e[0] == 0 { end = true; break; }
                        if e[0] == 0xe5 { long = false; continue; }
                        if e[11] == 0x0f { long = true; continue; }
                        let alias = core::mem::take(&mut long);
                        let name = &e[..11];
                        let start = (u32::from(le16(e, 20)) << 16) | u32::from(le16(e, 26));
                        let len = le32(e, 28) as usize;
                        if e[11] & 8 != 0 {
                            if start != 0 || len != 0 { return Err(CHAIN); }
                            continue;
                        }
                        if e[11] & 16 != 0 {
                            if len != 0 { return Err(CHAIN); }
                            if short(name, b".") || short(name, b"..") { continue; }
                            if start < 2 || dirs.len() >= 4096 { return Err(CHAIN); }
                            let child = if depth < 3 && short(name, path[depth]) {
                                if alias || seen[depth] { return Err("ambiguous boot directory"); }
                                seen[depth] = true;
                                depth + 1
                            } else { 4 };
                            dirs.try_reserve(1).map_err(|_| OOM)?;
                            dirs.push((start, child));
                            continue;
                        }
                        let file = match name {
                            b"A       ELF" => Some(File::A),
                            b"B       ELF" => Some(File::B),
                            b"SLOTS   ENV" => Some(File::Slots),
                            b"ONCE    ENV" => Some(File::Once),
                            _ => None,
                        };
                        let map = if let Some(f) = file.filter(|_| depth == 3) {
                            let m = &mut maps[f as usize];
                            if alias || e[11] & 0x07 != 0 || !m.0.is_empty() || len != f.size() {
                                return Err("bad boot file entry");
                            }
                            Some(m)
                        } else { None };
                        table.file(start, len, map)?;
                    }
                }
            }
        }
        if maps.iter().any(|m| m.0.is_empty()) { return Err(MISSING); }
        Ok(Self { dev, maps, serial })
    }

    pub fn serial(&self) -> u32 { self.serial }
    pub fn flush(&mut self) -> Result<()> { self.dev.flush() }

    fn visit(&mut self, file: File, offset: usize, len: usize,
             mut io: impl FnMut(&mut D, u64, core::ops::Range<usize>) -> Result<()>) -> Result<()> {
        if offset % SECTOR != 0 || len % SECTOR != 0 || offset > file.size() || len > file.size() - offset {
            return Err("outside boot file");
        }
        let mut skip = offset / SECTOR;
        let mut done = 0;
        for run in &self.maps[file as usize].0 {
            if done == len { break; }
            if skip >= run.sectors { skip -= run.sectors; continue; }
            let mut at = run.sector + skip as u64;
            let mut n = (run.sectors - skip).min((len - done) / SECTOR);
            skip = 0;
            while n != 0 {
                let sectors = n.min(8);
                let end = done + sectors * SECTOR;
                io(&mut self.dev, at, done..end)?;
                at += sectors as u64;
                done = end;
                n -= sectors;
            }
        }
        if done == len { Ok(()) } else { Err(CHAIN) }
    }

    pub fn read(&mut self, file: File, offset: usize, buf: &mut [u8]) -> Result<()> {
        self.visit(file, offset, buf.len(), |dev, at, r| dev.read(at, &mut buf[r]))
    }

    pub fn write(&mut self, file: File, offset: usize, buf: &[u8]) -> Result<()> {
        self.visit(file, offset, buf.len(), |dev, at, r| dev.write(at, &buf[r]))
    }
}
