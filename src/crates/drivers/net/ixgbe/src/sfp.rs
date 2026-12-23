//! Fixed 10G SFI on the 82599 SFP+ PF with a direct-attach cable.
//! Keep the board's NVM SerDes tuning. No module EEPROM programming,
//! optical rate switching or management firmware takeover.
use crate::regs::*;

pub trait Registers {
    fn read(&self, reg: usize) -> u32;
    fn write(&self, reg: usize, value: u32);
    fn delay_us(&self, us: u64);
}

/// See Linux ixgbe_82599.c (management ownership, TX_DISABLE and the
/// two-step link pipeline reset). A missing cable must not hide a port.
pub fn start(io: &impl Registers) -> bool {
    if io.read(LINKS) & LINKS_UP != 0 {
        return true;
    }
    if io.read(FWSM) & FWSM_MODE_MASK == FWSM_PASSTHROUGH
        && io.read(MANC) & MANC_RCV_TCO_EN != 0
        && io.read(FACTPS) & FACTPS_MNGCG == 0
    {
        return true;
    }
    let mode = io.read(AUTOC2);
    if mode & AUTOC2_10G_MODE != AUTOC2_SFI {
        return false;
    }
    if mode & AUTOC2_DISABLED != 0 {
        io.write(AUTOC2, mode & !AUTOC2_DISABLED);
    }
    let pins = io.read(ESDP);
    if pins & ESDP_TX_DISABLE != 0 {
        io.write(ESDP, pins & !ESDP_TX_DISABLE);
        let _ = io.read(STATUS);
        io.delay_us(100_000);
    }
    if io.read(LINKS) & LINKS_UP != 0 {
        return true;
    }

    // Temporarily toggle LMS[2] to restart the state machine. Restore
    // serial mode even on timeout so link detection can continue.
    let serial = (io.read(AUTOC) & !AUTOC_LMS) | AUTOC_SERIAL | AUTOC_RESTART;
    io.write(AUTOC, serial ^ (1 << 15));
    let mut started = false;
    for _ in 0..10 {
        io.delay_us(5000);
        if io.read(ANLP1) & ANLP1_STATE != 0 {
            started = true;
            break;
        }
    }
    io.write(AUTOC, serial);
    let _ = io.read(STATUS);
    started
}
