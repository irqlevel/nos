//! One owner for each allocation. Views can never outlive their buffers.
//! Shared fields use volatile accesses. Packet frames belong to net.
use core::cell::RefCell;
use kcore::dma::DmaBuffer;
use crate::pci::{Error, PciIo, Result};

pub const PAGE: usize = kcore::consts::PAGE_SIZE;

pub struct DmaBuf {
    buf: RefCell<DmaBuffer>,
    pub dev: u64,
    pub pages: usize,
}

pub struct Mem<'a> {
    buf: &'a RefCell<DmaBuffer>,
    start: usize,
    len: usize,
    pub dev: u64,
}

impl DmaBuf {
    pub fn new(_pci: &mut PciIo, bytes: usize) -> Result<Self> {
        let pages = bytes.div_ceil(PAGE);
        let mut buf = DmaBuffer::new(pages).ok_or(Error)?;
        if buf.pages() < pages {
            return Err(Error);
        }
        buf.as_mut_slice().fill(0);
        Ok(Self { dev: buf.phys(), pages, buf: RefCell::new(buf) })
    }

    pub fn all<const N: usize>(pci: &mut PciIo, sizes: [usize; N])
        -> core::result::Result<[Self; N], (usize, Error)>
    {
        let mut list = alloc::vec::Vec::with_capacity(N);
        for (i, n) in sizes.into_iter().enumerate() {
            list.push(Self::new(pci, n).map_err(|e| (i, e))?);
        }
        list.try_into().map_err(|_| (0, Error))
    }

    pub fn slice(&self, start: usize, len: usize) -> Mem<'_> {
        assert!(start.checked_add(len).is_some_and(|end| end <= self.pages * PAGE));
        Mem { buf: &self.buf, start, len, dev: self.dev + start as u64 }
    }

    pub fn set_be32(&self, off: usize, v: u32) {
        self.slice(off, 4).set_be32(0, v);
    }

    /// A whole, aligned send block, still ours until the doorbell record.
    pub fn put_block(&mut self, slot: usize, data: &[u8; crate::layout::wqe::WQEBB]) {
        let buf = self.buf.get_mut();
        let off = slot * crate::layout::wqe::WQEBB;
        for (i, word) in data.chunks_exact(8).enumerate() {
            assert!(buf.store(off + i * 8, u64::from_ne_bytes(word.try_into().unwrap())));
        }
    }
}

impl Mem<'_> {
    pub fn zero(&self) {
        let mut buf = self.buf.borrow_mut();
        for i in 0..self.len {
            assert!(buf.store(self.start + i, 0u8));
        }
    }

    pub fn u8(&self, off: usize) -> u8 {
        assert!(off < self.len);
        self.buf.borrow().load(self.start + off).unwrap()
    }

    pub fn set_u8(&self, off: usize, v: u8) {
        assert!(off < self.len && self.buf.borrow_mut().store(self.start + off, v));
    }

    pub fn be16(&self, off: usize) -> u16 {
        assert!(off.checked_add(2).is_some_and(|end| end <= self.len));
        u16::from_be(self.buf.borrow().load(self.start + off).unwrap())
    }

    pub fn be32(&self, off: usize) -> u32 {
        assert!(off.checked_add(4).is_some_and(|end| end <= self.len));
        u32::from_be(self.buf.borrow().load(self.start + off).unwrap())
    }

    pub fn set_be32(&self, off: usize, v: u32) {
        assert!(off.checked_add(4).is_some_and(|end| end <= self.len));
        assert!(self.buf.borrow_mut().store(self.start + off, v.to_be()));
    }

    pub fn set_be64(&self, off: usize, v: u64) {
        self.set_be32(off, (v >> 32) as u32);
        self.set_be32(off + 4, v as u32);
    }

    pub fn read(&self, off: usize, out: &mut [u8]) {
        assert!(off.checked_add(out.len()).is_some_and(|end| end <= self.len));
        let buf = self.buf.borrow();
        for (i, b) in out.iter_mut().enumerate() {
            *b = buf.load(self.start + off + i).unwrap();
        }
    }

    pub fn write(&self, off: usize, data: &[u8]) {
        assert!(off.checked_add(data.len()).is_some_and(|end| end <= self.len));
        let mut buf = self.buf.borrow_mut();
        for (i, b) in data.iter().enumerate() {
            assert!(buf.store(self.start + off + i, *b));
        }
    }
}
