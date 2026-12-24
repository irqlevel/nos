//! SquashFS 4, little-endian, gzip (zlib) compression. File block sizes
//! are read through a metadata cursor, never collected into a file-sized map.
use alloc::vec::Vec;
use crate::inflate::Inflater;
use super::{alloc_bytes, name, u16le, u32le, u64le, Emit, Node, Reader, Result, Visit,
            BAD, LIMIT, MAX_DIR, MAX_ENTRIES, MAX_FILE, OOM, UNSUPPORTED};

const META: usize = 8192;
const RAW: u32 = 1 << 24;
const NO_FRAGMENT: u32 = u32::MAX;

pub(super) struct Super {
    block: usize,
    inodes: u64,
    dirs: u64,
    fragments: u32,
    index: u64,
}

// The two scratch buffers hold at most one encoded and one decoded
// data block. Metadata has its own output so it survives a data read.
struct Decoder {
    inflate: Inflater,
    packed: Vec<u8>,
}

impl Decoder {
    fn new(max: usize) -> Result<Self> {
        Ok(Self { inflate: Inflater::new().ok_or(OOM)?, packed: alloc_bytes(max.max(META))? })
    }

    fn unpack(&mut self, r: &mut Reader<'_>, at: u64, n: usize, raw: bool, out: &mut [u8]) -> Result<usize> {
        if n == 0 || n > out.len() { return Err(BAD); }
        if raw {
            r.read(at, &mut out[..n])?;
            Ok(n)
        } else {
            let input = self.packed.get_mut(..n).ok_or(BAD)?;
            r.read(at, input)?;
            self.inflate.zlib(input, out).ok_or("damaged SquashFS block")
        }
    }

    fn data(&mut self, r: &mut Reader<'_>, at: u64, word: u32, bound: u64, out: &mut [u8]) -> Result<usize> {
        if word == 0 {
            out.fill(0);
            return Ok(out.len());
        }
        let n = word & !RAW;
        if at < 96 || at > bound || u64::from(n) > bound - at { return Err(BAD); }
        self.unpack(r, at, n as usize, word & RAW != 0, out)
    }
}

struct Cursor {
    data: Vec<u8>,
    pos: usize,
    len: usize,
    next: u64,
    end: u64,
}

impl Cursor {
    fn new(at: u64, offset: usize, end: u64) -> Result<Self> {
        if offset >= META || at > end { return Err(BAD); }
        Ok(Self { data: alloc_bytes(META)?, pos: offset, len: 0, next: at, end })
    }

    fn take<const N: usize>(&mut self, r: &mut Reader<'_>, d: &mut Decoder) -> Result<[u8; N]> {
        let mut out = [0; N];
        self.read(r, d, &mut out)?;
        Ok(out)
    }

    fn read(&mut self, r: &mut Reader<'_>, d: &mut Decoder, mut out: &mut [u8]) -> Result<()> {
        while !out.is_empty() {
            if self.pos >= self.len {
                if self.len != 0 { self.pos = 0; }
                let mut header = [0; 2];
                r.read(self.next, &mut header)?;
                let word = u16le(&header, 0);
                let n = (word & 0x7fff) as usize;
                self.next += 2;
                if self.next + n as u64 > self.end { return Err(BAD); }
                self.len = d.unpack(r, self.next, n, word & 0x8000 != 0, &mut self.data)?;
                if self.pos >= self.len { return Err(BAD); }
                self.next += n as u64;
            }
            let n = (self.len - self.pos).min(out.len());
            out[..n].copy_from_slice(&self.data[self.pos..self.pos + n]);
            self.pos += n;
            out = &mut out[n..];
        }
        Ok(())
    }
}

impl Super {
    pub(super) fn open(r: &mut Reader<'_>, b: &[u8; 96]) -> Result<(Self, Node)> {
        let block = u32le(b, 12) as usize;
        if u16le(b, 28) != 4 || u16le(b, 30) != 0 || u16le(b, 20) != 1
            || !(4096..=262144).contains(&block) || !block.is_power_of_two()
            || block.trailing_zeros() != u16le(b, 22) as u32 {
            return Err("expected SquashFS 4 gzip with 4-256 KiB blocks");
        }
        let end = u64le(b, 40);
        let fs = Self { block, inodes: u64le(b, 64), dirs: u64le(b, 72),
                        fragments: u32le(b, 16), index: u64le(b, 80) };
        if end > r.end || fs.inodes < 96 || fs.inodes >= fs.dirs || fs.dirs > end
            || (fs.fragments != 0 && !(fs.dirs..end).contains(&fs.index)) {
            return Err(BAD);
        }
        r.end = end;
        Ok((fs, Node { id: u64le(b, 32), len: 0, dir: true }))
    }

    fn inode(&self, node: Node) -> Result<Cursor> {
        Cursor::new(self.inodes + (node.id >> 16), (node.id & 65535) as usize, self.dirs)
    }

    pub(super) fn entries(&self, r: &mut Reader<'_>, node: Node, visit: &mut Visit<'_>) -> Result<()> {
        let mut decoder = Decoder::new(META)?;
        let mut inode = self.inode(node)?;
        let header = inode.take::<32>(r, &mut decoder)?;
        let (block, offset, size) = match u16le(&header, 0) {
            1 => (u32le(&header, 16), u16le(&header, 26), u32::from(u16le(&header, 24))),
            8 => {
                let more = inode.take::<8>(r, &mut decoder)?;
                (u32le(&header, 24), u16le(&more, 2), u32le(&header, 20))
            }
            _ => return Err(BAD),
        };
        // SquashFS counts three synthetic bytes for . and ..
        let mut left = size.checked_sub(3).ok_or(BAD)? as usize;
        if left > MAX_DIR as usize { return Err(LIMIT); }
        if left == 0 { return Ok(()); }
        let mut entries = Cursor::new(self.dirs + u64::from(block), offset as usize, r.end)?;
        let mut count = 0;
        while left > 0 {
            left = left.checked_sub(12).ok_or(BAD)?;
            let h = entries.take::<12>(r, &mut decoder)?;
            let n = u32le(&h, 0);
            if n >= 256 { return Err(BAD); }
            let base = u64::from(u32le(&h, 4)) << 16;
            for _ in 0..=n {
                count += 1;
                if count > MAX_ENTRIES { return Err(LIMIT); }
                let e = entries.take::<8>(r, &mut decoder)?;
                let len = u16le(&e, 6) as usize + 1;
                left = left.checked_sub(8 + len).ok_or(BAD)?;
                let mut buf = [0; 256];
                let field = buf.get_mut(..len).ok_or(BAD)?;
                entries.read(r, &mut decoder, field)?;
                let kind = u16le(&e, 4);
                if !matches!(kind, 1 | 2 | 8 | 9) { continue; }
                let id = base | u64::from(u16le(&e, 0));
                visit(name(field)?, Node { id, len: 0, dir: matches!(kind, 1 | 8) })?;
            }
        }
        Ok(())
    }

    pub(super) fn extract(&self, r: &mut Reader<'_>, node: Node, emit: &mut Emit<'_>) -> Result<u64> {
        let mut decoder = Decoder::new(self.block)?;
        let mut inode = self.inode(node)?;
        let h = inode.take::<32>(r, &mut decoder)?;
        let (mut at, len, fragment, offset) = match u16le(&h, 0) {
            2 => (u64::from(u32le(&h, 16)), u64::from(u32le(&h, 28)), u32le(&h, 20), u32le(&h, 24)),
            9 => {
                let more = inode.take::<24>(r, &mut decoder)?;
                (u64le(&h, 16), u64le(&h, 24), u32le(&more, 12), u32le(&more, 16))
            }
            _ => return Err(UNSUPPORTED),
        };
        if len > MAX_FILE { return Err(LIMIT); }
        let mut buf = alloc_bytes(self.block)?;
        let mut left = len as usize;
        while left >= self.block || (left != 0 && fragment == NO_FRAGMENT) {
            let word = u32le(&inode.take::<4>(r, &mut decoder)?, 0);
            let want = self.block.min(left);
            let data = &mut buf[..want];
            if decoder.data(r, at, word, self.inodes, data)? != want { return Err(BAD); }
            emit(data)?;
            at = at.checked_add(u64::from(word & !RAW)).ok_or(BAD)?;
            left -= want;
        }
        if fragment != NO_FRAGMENT {
            if left == 0 || fragment >= self.fragments { return Err(BAD); }
            let mut addr = [0; 8];
            r.read(self.index + u64::from(fragment / 512) * 8, &mut addr)?;
            let page = u64le(&addr, 0);
            if page < self.dirs { return Err(BAD); }
            let mut table = Cursor::new(page, (fragment % 512) as usize * 16, self.index)?;
            let entry = table.take::<16>(r, &mut decoder)?;
            let word = u32le(&entry, 8);
            if word == 0 { return Err(BAD); }
            let size = decoder.data(r, u64le(&entry, 0), word, self.inodes, &mut buf)?;
            let start = offset as usize;
            emit(buf[..size].get(start..start + left).ok_or(BAD)?)?;
        }
        Ok(len)
    }
}
