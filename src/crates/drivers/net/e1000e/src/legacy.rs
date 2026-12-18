//! Copper 8254x (e1000). The ring registers and descriptors match the
//! 82574's. Reset, the M88 PHY and the interrupt block predate PCIe.
//! Intel 8254x Gigabit Ethernet Controllers Software Developer's Manual,
//! and the silicon workarounds in Linux e1000_reset_hw and e1000_configure_tx.

use kcore::{io, klog, pci};
use kcore::time::delay_us;

use crate::regs::*;
use crate::{clear_filters, phy, read_mac, wait_for, Hardware, QUIET_BEFORE_RESET_US};

pub const PCI_DEVICE_82540EM: u16 = 0x100E;
pub const PCI_DEVICE_82544GC: u16 = 0x100C;
pub const PCI_DEVICE_82545EM: u16 = 0x100F;

const PCI_COMMAND_MEMORY: u16 = 1 << 1;
const CTRL_EXT_EE_RST: u32 = 1 << 13;
const CTRL_VME: u32 = 1 << 30;
const RESET_WAIT_US: u64 = 10;
const RESET_TRIES: u32 = 100;
const EEPROM_RELOAD_US: u64 = 5_000;
const TIPG: usize = 0x00410;
// IPGT, IPGR1 and IPGR2 for copper, in the three ten-bit fields.
const TIPG_COPPER: u32 = 8 | (8 << 10) | (6 << 20);
const PBA_RX_KB_8254X: u32 = 48;
pub const STATUS_PCIX_MODE: u32 = 1 << 13;

/// A reset through IOADDR/IODATA where firmware assigned and enabled
/// them. These parts can miss the acknowledgement of a PCI-X memory
/// write of CTRL.RST. The 8254x has its I/O window after the memory BAR
/// and the optional flash BAR. QEMU implements only the memory window.
#[cfg(target_arch = "x86_64")]
fn port_reset(dev: &pci::PciDevice, ctrl: u32) -> bool {
    const PCI_COMMAND_IO: u16 = 1;
    const IO_BAR: u32 = 1;
    const IO_MASK: u32 = !3;
    const MEMORY_TYPE: u32 = 6;
    const MEMORY_64: u32 = 4;
    const BAR_COUNT: u8 = 6;
    const DATA: u16 = 4;
    if dev.read_config16(PCI_COMMAND) & PCI_COMMAND_IO == 0 {
        return false;
    }
    // A 64-bit BAR's high address word can also have its low bit set.
    let mut bar = 0;
    while bar < BAR_COUNT {
        let raw = dev.get_bar(bar);
        if raw & IO_BAR == 0 {
            bar += if raw & MEMORY_TYPE == MEMORY_64 { 2 } else { 1 };
            continue;
        }
        let Ok(base) = u16::try_from(raw & IO_MASK) else { return false };
        if base == 0 || base & 7 != 0 {
            return false;
        }
        let addr = io::Port::<u32>::new(base);
        let data = io::Port::<u32>::new(base + DATA);
        addr.write(STATUS as u32);
        let status = data.read();
        if status == u32::MAX || status & STATUS_PCIX_MODE == 0 {
            return false;
        }
        addr.write(CTRL as u32);
        data.write(ctrl | CTRL_RST);
        return true;
    }
    false
}

fn reset(dev: &pci::PciDevice, regs: &io::MmioRegion) -> bool {
    regs.write32(IMC, u32::MAX);
    regs.write32(RCTL, 0);
    regs.write32(TCTL, TCTL_PSP);
    let status = regs.read32(STATUS);
    if status == u32::MAX {
        return false;
    }
    delay_us(QUIET_BEFORE_RESET_US);

    let ctrl = regs.read32(CTRL);
    #[cfg(target_arch = "x86_64")]
    let via_port = status & STATUS_PCIX_MODE != 0 && port_reset(dev, ctrl);
    #[cfg(not(target_arch = "x86_64"))]
    let via_port = false;
    if !via_port {
        regs.write32(CTRL, ctrl | CTRL_RST);
    }
    delay_us(RESET_WAIT_US);
    if !wait_for(RESET_WAIT_US, RESET_TRIES, || regs.read32(CTRL) & CTRL_RST == 0) {
        return false;
    }

    // Only the 82544 needs an explicit EEPROM reload. There is no
    // EECD.AUTO_RD completion flag on any of these parts.
    if dev.device == PCI_DEVICE_82544GC {
        regs.write32(CTRL_EXT, regs.read32(CTRL_EXT) | CTRL_EXT_EE_RST);
        let _ = regs.read32(STATUS);
    }
    delay_us(EEPROM_RELOAD_US);
    regs.write32(IMC, u32::MAX);
    let _ = regs.read32(ICR);
    true
}

pub fn setup(dev: &pci::PciDevice, regs: &io::MmioRegion) -> Option<Hardware> {
    // Keep bus mastering off until both rings and the interrupt are
    // installed. A firmware ring must never run during the takeover.
    dev.take();
    let cmd = dev.read_config16(PCI_COMMAND);
    dev.write_config16(PCI_COMMAND, (cmd | PCI_COMMAND_MEMORY) & !PCI_COMMAND_MASTER);
    if !reset(dev, regs) {
        klog!(0, "e1000: the MAC did not come back from reset");
        return None;
    }
    let Some(mac) = read_mac(regs) else {
        klog!(0, "e1000: no valid station address in RAL0/RAH0 after EEPROM reload");
        return None;
    };
    clear_filters(regs);
    regs.write32(PBA, PBA_RX_KB_8254X);
    regs.write32(TIPG, TIPG_COPPER);
    if dev.device != PCI_DEVICE_82544GC {
        let txdctl = regs.read32(TXDCTL0) & !TXDCTL_WTHRESH_MASK;
        regs.write32(TXDCTL0, txdctl | TXDCTL_FULL_TX_DESC_WB);
    }

    let ctrl = regs.read32(CTRL) & !(CTRL_FRCSPD | CTRL_FRCDPLX | CTRL_RFCE | CTRL_TFCE | CTRL_VME);
    regs.write32(CTRL, ctrl | CTRL_SLU);
    let Some(phy_id) = phy::setup_m88(regs) else {
        klog!(0, "e1000: cannot configure the copper PHY over MDIC");
        return None;
    };
    Some(Hardware { mac, phy_id, phy_blocked: false, manc: 0 })
}
