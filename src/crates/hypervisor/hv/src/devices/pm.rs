//! ACPI's fixed hardware, the registers a guest's OS drives itself: the PM1
//! event block -- status and enable -- the PM1 control register and the
//! power management timer, all on I/O ports; and the SCI, the interrupt the
//! event block raises, which is the 8259's IRQ 9. (ACPI 6.5, 4.8, "ACPI
//! Hardware Features"; the tables that tell a guest where these are, and
//! what they do, are `crate::acpi`'s.)
//!
//! What a guest does with them: its ACPI driver enables the events it
//! handles -- the power button's among them -- and, when one is set, takes
//! the SCI and clears the event's status by writing it back; its clock code
//! reads the timer; and its `poweroff` writes S5's sleep type into the
//! control register with the sleep enable bit, which is where it stops, the
//! machine off. The timer counts the host's time from when the guest was
//! made, at the rate the specification fixes, so it and the TSC -- the
//! host's own, which the host's clock is kept by -- agree.
//!
//! The machine is always in ACPI mode: SCI_EN reads set, and the FADT names
//! no SMI command port to switch modes with -- there is no firmware to hand
//! the events to. And it has no GPE block: nothing here raises a
//! general-purpose event.

use kcore::consts::NS_PER_SEC;

use crate::devices::ioapic::{self, IoApic, Pins};
use crate::timer::TimerStart;

/// CloudHv's single Generic Event Device. Above every ISA interrupt
/// and distinct from the PCI functions' INTx routes.
pub const BUTTON_GSI: usize = 16;
const _: () = assert!(BUTTON_GSI < ioapic::PINS);

/// Where the registers are: the event block (status, then enable), the
/// control register, and the timer -- a chipset's PMBASE block, laid out as
/// an ICH lays it out, at 0x600.
pub const PM1_EVT: u16 = 0x600;
pub const PM1_EVT_LEN: u8 = 4;
pub const PM1_CNT: u16 = 0x604;
pub const PM1_CNT_LEN: u8 = 2;
pub const PM_TMR: u16 = 0x608;
pub const PM_TMR_LEN: u8 = 4;
/// CloudHv's hardware-reduced sleep registers. Its firmware writes S5 to this
/// fixed address directly; the firmware FADT describes the same registers.
/// Their sleep type and enable bits are at 2 and 5 rather than PM1's 10 and 13.
pub const SLEEP_CONTROL: u16 = PM1_EVT;
pub const SLEEP_STATUS: u16 = PM1_EVT + 1;
/// The ports the block spans on the two machine kinds, the gaps included:
/// they float. CloudHv has no legacy PM1 blocks, so its sleep registers can
/// use the event block's address without sharing a register on one machine.
const FIRST: u16 = PM1_EVT;
const END: u16 = PM_TMR + PM_TMR_LEN as u16;
/// The status register's two bytes, then the enable register's.
const PM1_STS: u16 = PM1_EVT;
const PM1_EN: u16 = PM1_EVT + 2;

/// The SCI: IRQ 9, level-triggered, as a PC's is.
pub const SCI_IRQ: u8 = 9;

/// The sleep type the DSDT's `\_S5` names: what a guest writes to SLP_TYP to
/// be turned off. The only sleep state the machine offers.
pub const SLP_TYP_S5: u8 = 5;

/// The timer's rate, which the specification fixes: 3.579545 MHz.
pub const TIMER_HZ: u64 = 3_579_545;
/// Its width: 24 bits, the FADT's TMR_VAL_EXT being clear.
const TIMER_BITS: u32 = 24;
const TIMER_MASK: u64 = (1 << TIMER_BITS) - 1;

/* PM1 status and enable bits (ACPI 6.5, tables 4.16 and 4.17): each event's
 * status and enable are the same bit of the two registers. */
const TMR: u16 = 1 << 0;
const GBL: u16 = 1 << 5;
const PWRBTN: u16 = 1 << 8;
const SLPBTN: u16 = 1 << 9;
const RTC: u16 = 1 << 10;
const PCIEXP_WAKE: u16 = 1 << 14;
/// The enable bits a guest may set: every fixed event's, whether or not the
/// machine ever raises it -- an OS reads an enable back to learn whether the
/// hardware is there, and one that did not stick would be reported as
/// missing hardware (ACPICA's "Could not enable ... event").
const ENABLE_WRITABLE: u16 = TMR | GBL | PWRBTN | SLPBTN | RTC | PCIEXP_WAKE;

/* PM1 control bits (table 4.18). */
const SCI_EN: u16 = 1 << 0;
const BM_RLD: u16 = 1 << 1;
const SLP_TYP_SHIFT: u32 = 10;
const SLP_TYP_MASK: u16 = 0x7;
const SLP_EN: u16 = 1 << 13;
/// What of the control register reads back as written: BM_RLD, and the
/// sleep type. SCI_EN reads set whatever is written; GBL_RLS, which would
/// hand the global lock to firmware that never takes it, and SLP_EN are
/// write-only, and read as zero.
const CONTROL_KEPT: u16 = BM_RLD | (SLP_TYP_MASK << SLP_TYP_SHIFT);
const REDUCED_SLP_TYP_SHIFT: u8 = 2;
const REDUCED_SLP_EN: u8 = 1 << 5;

/// The registers, and the timer's zero.
pub struct Pm {
    /// PM1 status as latched -- the power button's, and any a guest set; the
    /// timer's carry is not kept here but worked out from the time
    /// (`timer_status`).
    status: u16,
    enable: u16,
    /// BM_RLD and SLP_TYP as last written.
    control: u16,
    /// CloudHv's machine has its reduced sleep registers where a legacy
    /// machine has PM1 status; its firmware uses that address directly.
    cloudhv: bool,
    /// The host's time the timer counts from.
    start: TimerStart,
    /// How many times the timer's top bit had flipped when its status was
    /// last cleared: TMR_STS is set once the count moves past it.
    carries_seen: u64,
    /// Times the SCI was delivered -- by the 8259 or the IO-APIC, the run
    /// loop counting -- and the power button pressed, and whether
    /// the guest's OS ever wrote the event enables or armed the GED's
    /// interrupt for a press, for a report.
    pub scis: u64,
    pub presses: u32,
    pub used: bool,
    /// The last sleep type written with the sleep enable bit that was not
    /// S5's: a state the DSDT does not offer, and nothing was done -- the
    /// guest waits for a wake that never comes, as on a chipset without the
    /// state. For a report: a guest should never ask.
    pub other_sleep: Option<u8>,
}

impl Pm {
    /// The registers at power-on, the timer at zero at `now` (host
    /// nanoseconds since boot).
    pub fn new(now: u64) -> Pm {
        Pm {
            status: 0,
            enable: 0,
            control: 0,
            cloudhv: false,
            start: TimerStart::new(now),
            carries_seen: 0,
            scis: 0,
            presses: 0,
            used: false,
            other_sleep: None,
        }
    }

    /// CloudHv's firmware machine: hardware-reduced sleep control and status
    /// at 0x600 and 0x601, the address its ResetSystem runtime writes.
    pub fn new_cloudhv(now: u64) -> Pm {
        let mut p = Self::new(now);
        p.cloudhv = true;
        p
    }

    pub fn owns(port: u16) -> bool {
        (FIRST..END).contains(&port)
    }

    /// The timer's ticks since its zero, not yet cut to its width.
    fn ticks(&self, now: u64) -> u64 {
        let ns = self.start.elapsed(now);
        /* In 128 bits: ns times the rate is past 64 within two months. */
        (u128::from(ns) * u128::from(TIMER_HZ) / u128::from(NS_PER_SEC)) as u64
    }

    /// Times the timer's top bit has flipped by `now`.
    fn carries(&self, now: u64) -> u64 {
        self.ticks(now) >> (TIMER_BITS - 1)
    }

    /// TMR_STS: set when the timer's top bit has flipped since the status
    /// was last cleared, `ticks` into its count.
    fn timer_status(&self, ticks: u64) -> u16 {
        if ticks >> (TIMER_BITS - 1) != self.carries_seen { TMR } else { 0 }
    }

    /// The SCI's level: an event whose status and enable are both set.
    pub fn sci(&self, now: u64) -> bool {
        let mut pending = self.status & self.enable;
        /* The timer's carry, worked out only when its event is enabled:
         * nothing else asks for it on every round. */
        if self.enable & TMR != 0 {
            pending |= self.timer_status(self.ticks(now));
        }
        pending != 0
    }

    /// Whether the guest has enabled the button and which interrupt to
    /// send now. The fixed button raises the SCI through its status bit.
    /// CloudHv has no PM1 block. Pulse its GED once per press, leaving
    /// the line low even if the guest reprograms it as level triggered.
    pub fn press_power_button(&mut self, io: Option<&mut IoApic>) -> (bool, Pins) {
        self.presses = self.presses.saturating_add(1);
        if self.cloudhv {
            let Some(io) = io.filter(|io| io.route(BUTTON_GSI).is_some()) else { return (false, 0) };
            let pins = io.edge(BUTTON_GSI);
            io.set_line(BUTTON_GSI, false);
            self.used |= pins != 0;
            return (pins != 0, pins);
        }
        self.status |= PWRBTN;
        (self.enable & PWRBTN != 0, 0)
    }

    /// A read of `size` bytes (1, 2 or 4) from `port`, at `now`: the bytes
    /// of whichever registers they fall in, and all ones past the block. A
    /// wide read of the timer is one reading of it.
    pub fn read(&self, port: u16, size: u8, now: u64) -> u32 {
        let ticks = self.ticks(now);
        let status = self.status | self.timer_status(ticks);
        let timer = (ticks & TIMER_MASK) as u32;
        let mut v = 0u32;
        for i in 0..u16::from(size.min(4)) {
            v |= u32::from(self.byte(port.wrapping_add(i), status, timer)) << (8 * i);
        }
        v
    }

    /// The byte at `port`, the status and the timer being `status` and
    /// `timer`.
    fn byte(&self, port: u16, status: u16, timer: u32) -> u8 {
        if self.cloudhv && (port == SLEEP_CONTROL || port == SLEEP_STATUS) {
            return 0;
        }
        match port {
            p if (PM1_STS..PM1_STS + 2).contains(&p) => status.to_le_bytes()[usize::from(p - PM1_STS)],
            p if (PM1_EN..PM1_EN + 2).contains(&p) => self.enable.to_le_bytes()[usize::from(p - PM1_EN)],
            p if (PM1_CNT..PM1_CNT + 2).contains(&p) => {
                (self.control | SCI_EN).to_le_bytes()[usize::from(p - PM1_CNT)]
            }
            p if (PM_TMR..PM_TMR + u16::from(PM_TMR_LEN)).contains(&p) => timer.to_le_bytes()[usize::from(p - PM_TMR)],
            _ => 0xFF,
        }
    }

    /// A write of `size` bytes (1, 2 or 4) from `port`, at `now`, byte by
    /// byte into whichever registers they fall in: status bits cleared where
    /// ones are written, enables and the control register's kept bits set as
    /// written, the timer and the gap left alone. Whether it turned the
    /// machine off: S5's sleep type with the sleep enable bit.
    pub fn write(&mut self, port: u16, size: u8, value: u32, now: u64) -> bool {
        let mut sleep = None;
        for i in 0..u16::from(size.min(4)) {
            let p = port.wrapping_add(i);
            let byte = (value >> (8 * i)) as u8;
            if self.cloudhv && (p == SLEEP_CONTROL || p == SLEEP_STATUS) {
                if p == SLEEP_CONTROL && byte & REDUCED_SLP_EN != 0 {
                    sleep = Some((byte >> REDUCED_SLP_TYP_SHIFT) & SLP_TYP_MASK as u8);
                }
            } else if (PM1_STS..PM1_STS + 2).contains(&p) {
                let bits = u16::from(byte) << (8 * (p - PM1_STS));
                self.status &= !bits;
                if bits & TMR != 0 {
                    self.carries_seen = self.carries(now);
                }
            } else if (PM1_EN..PM1_EN + 2).contains(&p) {
                let shift = 8 * (p - PM1_EN);
                let mask = 0xFFu16 << shift;
                self.enable = (self.enable & !mask) | ((u16::from(byte) << shift) & mask & ENABLE_WRITABLE);
                self.used = true;
            } else if (PM1_CNT..PM1_CNT + 2).contains(&p) {
                let shift = 8 * (p - PM1_CNT);
                let bits = u16::from(byte) << shift;
                let mask = 0xFFu16 << shift;
                self.control = (self.control & !mask) | (bits & mask & CONTROL_KEPT);
                if bits & SLP_EN != 0 {
                    sleep = Some(((self.control >> SLP_TYP_SHIFT) & SLP_TYP_MASK) as u8);
                }
            }
        }
        match sleep {
            Some(t) if t == SLP_TYP_S5 => true,
            Some(t) => {
                self.other_sleep = Some(t);
                false
            }
            None => false,
        }
    }

    /// Its registers, and its timer as how long it had counted at `now`, for
    /// a VM's state (`vmstate`).
    pub fn save(&self, now: u64) -> vmstate::Pm {
        vmstate::Pm {
            status: self.status, enable: self.enable, control: self.control,
            elapsed_ns: self.start.elapsed(now), carries_seen: self.carries_seen, scis: self.scis,
            presses: self.presses, used: self.used, other_sleep: self.other_sleep,
        }
    }

    /// Its timer's zero moved on by `delta` (`LinuxGuest::rebase`).
    pub fn shift(&mut self, delta: u64) {
        self.start.shift(delta);
    }

    /// Made what `s` says, its timer going on from `now` where it stood.
    pub fn restore(&mut self, s: &vmstate::Pm, now: u64) -> vmstate::Result<()> {
        if s.enable & !ENABLE_WRITABLE != 0 || s.control & !CONTROL_KEPT != 0 {
            return Err(vmstate::Error("PM1's enables or control with a bit no write leaves"));
        }
        if s.other_sleep.is_some_and(|t| u16::from(t) > SLP_TYP_MASK) {
            return Err(vmstate::Error("a sleep type past its field"));
        }
        *self = Pm {
            status: s.status, enable: s.enable, control: s.control, cloudhv: self.cloudhv,
            start: TimerStart::restore(now, s.elapsed_ns),
            carries_seen: s.carries_seen, scis: s.scis, presses: s.presses, used: s.used, other_sleep: s.other_sleep,
        };
        Ok(())
    }
}
