//! BAR0's initialization segment and firmware-allocated UARs.
//! The control path shares only the first queue's doorbell page.
use alloc::sync::Arc;
use kcore::{dma::PhysMapping, pci::PciDevice};
use crate::hca::Failed;

const COMMAND: u16 = 4;
const MEMORY: u16 = 2;
const MASTER: u16 = 4;
const INIT_PAGES: usize = 2;
const PAGE: u64 = crate::dma::PAGE as u64;

#[derive(Debug)]
pub struct Error;
pub type Result<T> = core::result::Result<T, Error>;

pub struct PciIo {
    pub dev: PciDevice,
    base: u64,
    init: PhysMapping,
    uar: Option<Arc<PhysMapping>>,
    offset: u64,
}

impl PciIo {
    pub fn new(dev: PciDevice) -> Result<Self> {
        let base = dev.bar_address(0);
        if base == 0 || !base.is_multiple_of(PAGE) {
            return Err(Error);
        }
        let init = PhysMapping::map(base, INIT_PAGES).ok_or(Error)?;
        Ok(Self { dev, base, init, uar: None, offset: 0 })
    }

    pub fn enable(&self) -> core::result::Result<u16, Failed> {
        self.dev.take();
        let saved = self.dev.read_config16(COMMAND);
        let bits = MEMORY | MASTER;
        self.dev.write_config16(COMMAND, saved | bits);
        if self.dev.read_config16(COMMAND) & bits != bits {
            self.disable(saved);
            return Err(Failed);
        }
        Ok(saved)
    }

    pub fn disable(&self, saved: u16) {
        self.dev.write_config16(COMMAND, saved & !MASTER);
        if self.dev.read_config16(COMMAND) & MASTER != 0 {
            alarm!("mlx5: bus mastering still enabled after shutdown");
        }
    }

    pub fn map_uar(&mut self, uar: u32, log_size: u32) -> core::result::Result<u64, Failed> {
        let (off, page) = self.uar_page(uar, log_size)?;
        self.uar = Some(page);
        self.offset = off;
        Ok(off)
    }

    pub fn uar_page(&self, uar: u32, log_size: u32) -> core::result::Result<(u64, Arc<PhysMapping>), Failed> {
        // The MT2894 PF on this board has a 32 MiB aperture. Reject a
        // firmware result outside it or in the initialization segment.
        const LIMIT: u64 = 32 << 20;
        let off = PAGE.checked_shl(log_size).and_then(|n| n.checked_mul(uar.into()))
            .filter(|&off| (0x5000..LIMIT).contains(&off)).ok_or(Failed)?;
        let addr = self.base.checked_add(off).ok_or(Failed)?;
        Ok((off, Arc::new(PhysMapping::map(addr, 1).ok_or(Failed)?)))
    }

    pub fn tx_uar(&self) -> Option<Arc<PhysMapping>> {
        self.uar.clone()
    }

    pub fn mem_read32(&self, bar: u8, off: u64) -> Result<u32> {
        if bar != 0 || off >= self.init.len() as u64 || off & 3 != 0 {
            return Err(Error);
        }
        Ok(self.init.region().read32(off as usize))
    }

    pub fn mem_write32(&self, bar: u8, off: u64, v: u32) -> Result<()> {
        if bar != 0 || off & 3 != 0 {
            return Err(Error);
        }
        if off < self.init.len() as u64 {
            self.init.region().write32(off as usize, v);
        } else {
            let at = off.checked_sub(self.offset).filter(|&n| n < PAGE).ok_or(Error)?;
            self.uar.as_ref().ok_or(Error)?.region().write32(at as usize, v);
        }
        Ok(())
    }
}

pub fn stop_dma(dev: &PciDevice) {
    dev.write_config16(COMMAND, dev.read_config16(COMMAND) & !MASTER);
    if dev.read_config16(COMMAND) & MASTER != 0 {
        alarm!("mlx5: failed to stop PCI bus master");
    }
}
