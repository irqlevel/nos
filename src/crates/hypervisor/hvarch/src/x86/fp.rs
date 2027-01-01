//! The x87, SSE and AVX registers and XCR0, which neither `vmrun` nor
//! `vmlaunch` switches: the host CPU's control bits for them while its
//! extension is on, and each guest's registers ([`GuestFp`]).
//!
//! A guest's registers are put into the CPU before its entry and taken back
//! after its exit, by [`super::svm::Guest::run`] and [`super::vmx::Guest::run`]
//! -- XRSTOR and XSAVE, in XSAVE's standard format, where the CPU has XSAVE;
//! FXRSTOR and FXSAVE, the x87 and SSE alone, where it has not -- and its
//! XCR0, which says what of them the guest may use (AVX's upper halves of the
//! YMM registers above all), made the CPU's for the length of its run. A
//! guest cannot change XCR0 itself: its XSETBV always exits (AMD-V's
//! intercept, which `svm` sets on every entry; VT-x's, unconditional), and
//! the run loop in `hv` writes the guest's through [`GuestFp::set_xcr0`].
//!
//! Registers are put back only when the CPU does not hold the guest's still
//! (`kcore::simd::guest`, the kernel's table of whose registers each CPU
//! holds). Both short SIMD sections and preemptible workers invalidate
//! this cache before taking ownership (kernel/simd.h).
//! And then all of what the CPU switches is put
//! back, whatever the guest's XCR0 says ([`MASK`]): the upper halves of the
//! YMM registers, which a guest whose XCR0 leaves out AVX cannot reach now
//! but can as soon as it sets it, are never another guest's. They are saved
//! as the guest's XCR0 has them: what XCR0 leaves out the guest cannot have
//! changed -- an AVX instruction faults without it, an SSE one leaves the
//! upper halves alone -- and the area still holds it. Wide profiles extend
//! this invariant to ZMM, opmasks and tiles. PKRU remains separate.
//!
//! What is not switched on one kind of host: an AMD CPU before Zen 2, which
//! has no XSAVEERPTR (CPUID 0x80000008 EBX bit 2), saves and restores the x87
//! error pointers -- FIP, FDP, FOP -- only while an x87 exception is pending
//! (Linux's X86_BUG_FXSAVE_LEAK). There a guest's restore leaves the last
//! guest's last x87 instruction and operand addresses in the registers it
//! can read. Linux clears them before each restore (`fnclex; emms; fild`);
//! this does not -- the machines it runs on (Zen 2 and later, Intel's) have
//! the feature -- and a host without it leaks those addresses between its
//! guests, nothing more.
//!
//! PKRU, the protection keys' rights, is switched by RDPKRU after every
//! exit and WRPKRU where the CPU holds another guest's -- not through the
//! area: a guest changes it by WRPKRU whatever its XCR0 says, and an XSAVE
//! under an XCR0 without it would leave it out. Both need CR4.PKE, which is
//! set beside OSXSAVE while the extension is on, where the CPU has PKU; it
//! changes nothing this kernel does, whose pages are supervisor pages all,
//! to which protection keys do not apply. PKRU is in XCR0's components a
//! guest is offered ([`offered`]), and its own XCR0 may have it or not.
//!
//! The kernel sets CR4.OSFXSR at boot, and CR4.OSXSAVE with XCR0 the x87,
//! SSE and AVX where the CPU has AVX, for its SIMD sections (hal/simd.h);
//! `on` sets what of OSFXSR and OSXSAVE it finds clear -- OSXSAVE on a CPU
//! with XSAVE and no AVX -- and PKE, once, when the extension is turned on
//! for a CPU, rather than around every entry: two serializing writes of CR4
//! an entry and an XGETBV, under a nested hypervisor an exit to the outer one
//! for each, were a fifth of an exit on real silicon and more than the world
//! switch itself under nested KVM. XCR0 is whatever the last guest's entry
//! made it, until `off` puts back the one `on` found -- a section that finds
//! a guest's without AVX makes it the kernel's again for itself. That the
//! kernel's code outside its sections uses none of these registers is held
//! by the build, not by a fault: the compilers are told to use none, and
//! nothing else in the image does.
//!
//! What was there is remembered per CPU, so `off` puts back exactly what
//! `on` found: a CPU the extension goes off for is as it booted.

use core::arch::asm;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use alloc::vec::Vec;
use kcore::consts::MAX_CPUS;
use kcore::simd::guest::Entry;

use super::cpu;
use super::xstate::{self, Profile, XFD, XFD_ERR, XSS, TILEDATA};
use crate::{Error, Result};

/// The numbers guests' registers are known by, in the kernel's table of
/// whose registers each CPU holds (`kcore::simd::guest`): the guest whose
/// load was the last on a CPU, or 0 -- nobody's, as a SIMD section leaves
/// them. What lets an entry skip the load: the host touches those registers
/// only in a section or worker, which invalidates the cache. Between a guest's
/// exit on a CPU and its next entry there they still hold what its save at
/// the exit saved, unless another guest's entry, a worker or a section came in
/// between, which the table then says. A number is never given twice, so a
/// guest dropped and another made in its memory cannot be taken for it; and
/// it is on one CPU at most, the last its guest loaded on: a guest's task
/// can move (`hv run` without a CPU is one the scheduler places), and marked
/// on both, a guest that ran on A, then B, then A again would skip its load
/// on A and go on with the registers of its first stay there -- the table
/// takes the number off every other CPU as it puts it on this one.
static NEXT_OWNER: AtomicU64 = AtomicU64::new(1);

/// A number no guest has had, for the guest being made.
fn owner_id() -> u64 {
    NEXT_OWNER.fetch_add(1, Ordering::Relaxed)
}

/// XCR0's components, as far as a guest is given them: the x87; SSE's XMM
/// registers and MXCSR; AVX's upper halves of the YMM registers; PKRU.
pub const XCR0_X87: u64 = 1 << 0;
pub const XCR0_SSE: u64 = 1 << 1;
pub const XCR0_AVX: u64 = 1 << 2;
pub const XCR0_PKRU: u64 = 1 << 9;
/// What of those the area holds: PKRU it never does, switched by RDPKRU and
/// WRPKRU instead.
const AREA_COMPONENTS: u64 = XCR0_X87 | XCR0_SSE | XCR0_AVX;

/// CPUID's leaf of XSAVE's components, and its subleaves of AVX's and
/// PKRU's; PKRU's size.
const LEAF_XSAVE: u32 = 0xD;
const SUBLEAF_AVX: u32 = 2;
const SUBLEAF_PKRU: u32 = 9;
const PKRU_BYTES: u32 = 8;
/// Leaf 1 ECX: AVX.
const ECX_AVX: u32 = 1 << 28;
/// Leaf 7 ECX: PKU, RDPKRU and WRPKRU and protection keys.
const LEAF_STRUCTURED: u32 = 7;
const ECX7_PKU: u32 = 1 << 3;
/// CR4.PKE: protection keys on, RDPKRU and WRPKRU with them.
const CR4_PKE: u64 = 1 << 22;

/* The area a guest's registers are kept in, in XSAVE's standard format: the
 * legacy region FXSAVE writes, 512 bytes; the header, 64; and AVX's
 * component, 256, at the offset every CPU with AVX gives it -- which
 * `supported` checks, since XSAVE writes a component wherever CPUID says it
 * goes. Wide profiles add the checked standard offsets from leaf D. */
const LEGACY_BYTES: usize = 512;
const HEADER_BYTES: usize = 64;
const AVX_OFFSET: usize = LEGACY_BYTES + HEADER_BYTES;
const AVX_BYTES: usize = 256;
const AREA_BYTES: usize = AVX_OFFSET + AVX_BYTES;
/// Where the legacy region keeps the x87 control word and MXCSR, and where
/// the header keeps XSTATE_BV: the components the area holds -- XRSTOR puts
/// a component whose bit is clear into its initial state instead.
const FCW_AT: usize = 0;
const MXCSR_AT: usize = 24;
const XSTATE_BV_AT: usize = LEGACY_BYTES;
/// The control word and MXCSR out of reset.
const FCW_RESET: u16 = 0x0040;
const MXCSR_RESET: u32 = 0x1F80;

/// The allocation never moves or grows after construction. slice::align_to
/// is unnecessary here: the offset is at most 63 and the backing bytes are
/// all initialized, including gaps left by components which we skip.
struct Area {
    storage: Vec<u8>,
    start: usize,
    len: usize,
}

impl Area {
    fn reset(len: usize) -> Result<Self> {
        if !(AREA_BYTES..=16384).contains(&len) { return Err(Error::HostState); }
        let mut storage = Vec::new();
        storage.try_reserve_exact(len + 63).map_err(|_| Error::NoMemory)?;
        storage.resize(len + 63, 0u8);
        let start = storage.as_ptr().align_offset(64);
        if start > 63 { return Err(Error::HostState); }
        let mut a = Self { storage, start, len };
        a.bytes_mut()[FCW_AT..FCW_AT + 2].copy_from_slice(&FCW_RESET.to_le_bytes());
        a.bytes_mut()[MXCSR_AT..MXCSR_AT + 4].copy_from_slice(&MXCSR_RESET.to_le_bytes());
        a.set_xstate_bv(XCR0_X87 | XCR0_SSE);
        Ok(a)
    }

    fn bytes(&self) -> &[u8] { &self.storage[self.start..self.start + self.len] }
    fn bytes_mut(&mut self) -> &mut [u8] { &mut self.storage[self.start..self.start + self.len] }

    fn xstate_bv(&self) -> u64 {
        let mut b = [0; 8];
        b.copy_from_slice(&self.bytes()[XSTATE_BV_AT..XSTATE_BV_AT + 8]);
        u64::from_le_bytes(b)
    }

    fn set_xstate_bv(&mut self, value: u64) {
        self.bytes_mut()[XSTATE_BV_AT..XSTATE_BV_AT + 8].copy_from_slice(&value.to_le_bytes());
    }
}

/// The XCR0 components the CPU this runs on can keep a guest's registers
/// in: the x87 and SSE where it has XSAVE -- every CPU with XSAVE has both --
/// and AVX with them where it has that too, laid out where the area has
/// room for it; and PKRU where it has PKU and XCR0 takes it, switched apart
/// from the area. 0 where it has no XSAVE: its guests have FXSAVE's
/// registers alone.
pub fn supported() -> u64 {
    const LEAF_FEATURES: u32 = 1;
    let Some(features) = cpu::cpuid(LEAF_FEATURES) else { return 0 };
    if features.ecx & cpu::ECX_XSAVE == 0 {
        return 0;
    }
    let Some(components) = cpu::cpuid_count(LEAF_XSAVE, 0) else { return 0 };
    let has = u64::from(components.eax) | u64::from(components.edx) << 32;
    if has & (XCR0_X87 | XCR0_SSE) != XCR0_X87 | XCR0_SSE {
        return 0;
    }
    let avx_fits = cpu::cpuid_count(LEAF_XSAVE, SUBLEAF_AVX)
        .map_or(false, |c| c.ebx as usize == AVX_OFFSET && c.eax as usize == AVX_BYTES);
    let avx = features.ecx & ECX_AVX != 0 && has & XCR0_AVX != 0 && avx_fits;
    /* PKRU where the CPU has PKU and XCR0 takes it -- and its component is
     * as every CPU with it has it, 8 bytes past AVX's, what the guest is told
     * of it in leaf 0xD being the host's. */
    let pkru_fits = cpu::cpuid_count(LEAF_XSAVE, SUBLEAF_PKRU)
        .map_or(false, |c| c.eax == PKRU_BYTES && c.ebx as usize >= AREA_BYTES);
    let pkru = has & XCR0_PKRU != 0
        && pkru_fits
        && cpu::cpuid_count(LEAF_STRUCTURED, 0).map_or(false, |c| c.ecx & ECX7_PKU != 0);
    XCR0_X87 | XCR0_SSE | if avx { XCR0_AVX } else { 0 } | if pkru { XCR0_PKRU } else { 0 }
}

/// Wide guests may be moved by the scheduler. Require identical validated
/// layout and feature sets on all online CPUs, including dormant components.
pub fn profile_size(profile: Profile) -> Option<usize> {
    let kind = match profile {
        Profile::Legacy => return Some(AREA_BYTES),
        Profile::Avx512 => kcore::simd::Profile::Avx512,
        Profile::Amx => kcore::simd::Profile::Amx,
    };
    let len = kind.uniform_size();
    if len <= AREA_BYTES || supported() & XCR0_AVX == 0 { return None; }
    if profile == Profile::Amx && !kcore::cpu::online_mask().iter().all(amx_ready) {
        return None;
    }
    Some(len)
}

// CPUID.D.1 alone does not guarantee that a nested VT-x host can let
// XSAVES execute. Check each online CPU, including before hv on. Cache
// positive probes for the life of this module and recheck on enable.
static AMX_READY: [AtomicBool; MAX_CPUS] = [const { AtomicBool::new(false) }; MAX_CPUS];

fn xsave_features() -> u32 {
    cpu::cpuid_count(LEAF_XSAVE, 1).map_or(0, |c| c.eax)
}

fn amx_ready(cpu: u32) -> bool {
    let Some(ready) = AMX_READY.get(cpu as usize) else { return false };
    if ready.load(Ordering::Relaxed) { return true; }
    kcore::cpu::run_on_with(cpu, ready, |slot| {
        let xsaves = match super::Caps::probe().detail {
            super::Detail::Svm(_) => true, // no secondary enable control
            super::Detail::Vmx(caps) => caps.has(super::vmx::SEC_ENABLE_XSAVES),
            super::Detail::None => false,
        };
        slot.store(xstate::amx_available(xsave_features(), xsaves), Ordering::Relaxed);
    }) && ready.load(Ordering::Relaxed)
}

/// What MXCSR may hold on this machine: its MXCSR_MASK, as FXSAVE writes
/// it -- 0 there meaning the architecture's default, every bit but DAZ.
/// Asked of the CPU once, as [`offered`] is.
fn mxcsr_mask() -> u32 {
    const DEFAULT: u32 = 0xFFBF;
    const MASK_AT: usize = 28;
    let known = MXCSR_MASK.load(Ordering::Relaxed);
    if known != 0 {
        return known as u32;
    }
    #[repr(C, align(64))]
    struct Scratch([u8; LEGACY_BYTES]);
    let mut scratch = Scratch([0; LEGACY_BYTES]);
    // SAFETY: FXSAVE writes the aligned legacy region, CR4.OSFXSR is set.
    unsafe { asm!("fxsave64 [{}]", in(reg) scratch.0.as_mut_ptr(), options(nostack, preserves_flags)) };
    let b = &scratch.0[MASK_AT..MASK_AT + 4];
    let mask = match u32::from_le_bytes([b[0], b[1], b[2], b[3]]) {
        0 => DEFAULT,
        m => m,
    };
    MXCSR_MASK.store(u64::from(mask), Ordering::Relaxed);
    mask
}

/// What [`mxcsr_mask`] found, 0 until it is first asked.
static MXCSR_MASK: AtomicU64 = AtomicU64::new(0);

/// What [`offered`] answers: `UNASKED` until it is first asked.
static OFFERED: AtomicU64 = AtomicU64::new(UNASKED);
const UNASKED: u64 = u64::MAX;

/// The XCR0 components a guest is offered -- its CPUID's leaf 0xD, and what
/// its XSETBVs may turn on: what the CPU first asked can keep, and that from
/// then on, as a guest's CPUID has to stay. A CPU unlike that one -- none
/// this kernel runs on -- is refused an entry whose XCR0 it cannot take
/// ([`GuestFp::entry`]) rather than fault in XSETBV.
pub fn offered() -> u64 {
    let known = OFFERED.load(Ordering::Relaxed);
    if known != UNASKED {
        return known;
    }
    match OFFERED.compare_exchange(UNASKED, supported(), Ordering::Relaxed, Ordering::Relaxed) {
        Ok(_) => OFFERED.load(Ordering::Relaxed),
        Err(first) => first,
    }
}

/// Per CPU: the XCR0 its guests' registers are put back under -- what it
/// keeps of them, [`supported`] there, PKRU among them where it switches
/// that -- or 0 where it has no XSAVE, or the extension is off. Written by
/// `on` and `off` on that CPU with interrupts off, and read by its entries,
/// with interrupts off.
static MASK: [AtomicU64; MAX_CPUS] = [const { AtomicU64::new(0) }; MAX_CPUS];

fn mask(cpu: u32) -> u64 {
    MASK.get(cpu as usize).map_or(0, |m| m.load(Ordering::Relaxed))
}

/// Per CPU: the CR4 bits `on` added (to take away again), and the XCR0 and
/// IA32_XSS it found, each with [`SAVED`] set when it is to be put back.
/// Written by `on` and `off` on that CPU, with interrupts off, and read by
/// nothing else.
struct Saved {
    cr4_added: AtomicU64,
    xcr0: AtomicU64,
    xss: AtomicU64,
}

const SAVED: u64 = 1 << 63;

static SAVED_STATE: [Saved; MAX_CPUS] = [const {
    Saved { cr4_added: AtomicU64::new(0), xcr0: AtomicU64::new(0), xss: AtomicU64::new(0) }
}; MAX_CPUS];

/// Set `CR4.OSFXSR`, and `CR4.OSXSAVE` where there is XSAVE, on the CPU this
/// runs on, and `CR4.PKE` where it switches PKRU, for RDPKRU and WRPKRU;
/// make its XCR0 what its guests' registers are put back under, and
/// keep IA32_XSS zero until [`off`]. This excludes host supervisor
/// components from XSAVES and XRSTORS, including on AMD-V where neither
/// instruction needs a separate enable control.
///
/// # Safety
/// On the CPU it is for, with interrupts off, as the extension is being
/// turned on there; `off` runs on the same CPU before the extension is off.
pub unsafe fn on(backend_xsaves: bool) {
    let cpu = kcore::cpu::id() as usize;
    let (Some(saved), Some(slot)) = (SAVED_STATE.get(cpu), MASK.get(cpu)) else { return };
    let xsave = cpu::has_xsave();
    let mask = if xsave { supported() } else { 0 };
    let cr4 = cpu::read_cr4();
    let wanted = cpu::CR4_OSFXSR | if xsave { cpu::CR4_OSXSAVE } else { 0 }
        | if mask & XCR0_PKRU != 0 { CR4_PKE } else { 0 };
    unsafe { cpu::write_cr4(cr4 | wanted) };
    saved.cr4_added.store(wanted & !cr4, Ordering::Relaxed);
    if !xsave {
        slot.store(0, Ordering::Relaxed);
        return;
    }
    /* With no switch of the SSE component -- no CPU with XSAVE lacks it --
     * guests keep to FXSAVE's registers, and XCR0 to the x87 alone. The
     * XCR0 of the area's components, PKRU not among them. */
    let xcr0 = unsafe { cpu::xgetbv0() };
    // An IPI may have interrupted a worker. Its transient XCR0 must
    // neither be changed here nor become the baseline restored by off().
    let busy = kcore::simd::busy();
    let baseline = if busy && mask & XCR0_AVX != 0 { AREA_COMPONENTS } else { xcr0 };
    saved.xcr0.store(baseline | SAVED, Ordering::Relaxed);
    if !busy {
        unsafe { set_xcr0(if mask != 0 { mask & AREA_COMPONENTS } else { XCR0_X87 }) };
    }
    let d1 = xsave_features();
    if d1 & xstate::XSAVES != 0 {
        let xss = unsafe { cpu::rdmsr(XSS) };
        if xss != 0 {
            unsafe { cpu::wrmsr(XSS, 0) };
            saved.xss.store(xss | SAVED, Ordering::Relaxed);
        }
    }
    let amx = xstate::amx_available(d1, backend_xsaves);
    AMX_READY[cpu].store(amx, Ordering::Relaxed);
    let extra = if amx && kcore::simd::Profile::Amx.area_size(cpu as u32) != 0 {
        Profile::Amx.extra()
    } else if kcore::simd::Profile::Avx512.area_size(cpu as u32) != 0 {
        Profile::Avx512.extra()
    } else { 0 };
    slot.store(mask | extra, Ordering::Relaxed);
}

/// Put back what [`on`] changed on the CPU this runs on.
///
/// # Safety
/// On the CPU `on` ran on, with interrupts off, before its extension goes
/// off.
pub unsafe fn off() {
    let cpu = kcore::cpu::id() as usize;
    let Some(saved) = SAVED_STATE.get(cpu) else { return };
    if let Some(slot) = MASK.get(cpu) {
        slot.store(0, Ordering::Relaxed);
    }
    let xss = saved.xss.swap(0, Ordering::Relaxed);
    if xss & SAVED != 0 {
        unsafe { cpu::wrmsr(XSS, xss & !SAVED) };
    }
    /* OSXSAVE is still set: `on` set it with the XCR0 it saved. */
    let xcr0 = saved.xcr0.swap(0, Ordering::Relaxed);
    if xcr0 & SAVED != 0 && !kcore::simd::busy() {
        unsafe { set_xcr0(xcr0 & !SAVED) };
    }
    let added = saved.cr4_added.swap(0, Ordering::Relaxed);
    unsafe { cpu::write_cr4(cpu::read_cr4() & !added) };
    /* Whatever a guest left in the registers stays, and is nobody's. */
    kcore::simd::guest::registers_lost(cpu as u32);
}

/// Make XCR0 `value`, unless it is already: XSETBV serializes, and under a
/// nested hypervisor is an exit to it, where XGETBV is neither.
///
/// # Safety
/// CR4.OSXSAVE is set on this CPU, and `value` is an XCR0 it takes.
unsafe fn set_xcr0(value: u64) {
    if unsafe { cpu::xgetbv0() } != value {
        unsafe { cpu::xsetbv0(value) };
    }
}

/// A guest CPU's x87, SSE and AVX registers, its PKRU and its XCR0: what an
/// entry puts into the CPU ([`GuestFp::load`]) and its exit takes back out
/// ([`GuestFp::save`]).
pub struct GuestFp {
    area: Area,
    profile: Profile,
    offered: u64,
    layout: xstate::Layout,
    xfd: u64,
    xfd_err: u64,
    host_xfd: u64,
    host_err: u64,
    /// Its PKRU, 0 out of reset -- INIT leaves it -- where the CPU switches
    /// it.
    pkru: u32,
    /// The guest's XCR0: the x87 alone out of reset, and what its XSETBVs
    /// were let make it since ([`GuestFp::set_xcr0`]). INIT leaves it.
    xcr0: u64,
    /// The number its registers are known by in the kernel's table of
    /// whose registers each CPU holds ([`owner_id`]).
    id: u64,
    /// How many entries put its registers back, the CPU holding another's.
    loads: u64,
}

impl GuestFp {
    pub fn new() -> Result<Self> {
        Ok(Self { area: Area::reset(AREA_BYTES)?, profile: Profile::Legacy, offered: offered(), layout: xstate::Layout::default(), xfd: 0, xfd_err: 0,
                  host_xfd: 0, host_err: 0, pkru: 0, xcr0: XCR0_X87, id: owner_id(), loads: 0 })
    }

    /// Set once before first entry. The HAL validated component sizes
    /// and standard offsets on every eligible CPU before publication.
    pub fn configure(&mut self, profile: Profile) -> Result<()> {
        if self.loads != 0 || self.profile != Profile::Legacy { return Err(Error::HostState); }
        if profile == Profile::Legacy { return Ok(()); }
        let len = profile_size(profile).ok_or(Error::HostState)?;
        let mut layout = xstate::Layout::default();
        for (i, id) in xstate::IDS.iter().enumerate() {
            if profile.extra() & (1 << id) != 0 {
                layout.offsets[i] = cpu::cpuid_count(LEAF_XSAVE, *id).ok_or(Error::HostState)?.ebx as usize;
            }
        }
        if layout.size(profile) != Some(len) { return Err(Error::HostState); }
        self.area = Area::reset(len)?;
        self.layout = layout;
        self.offered = supported() | profile.extra();
        self.profile = profile;
        Ok(())
    }

    /// Further restrict XSETBV and state import to the bits CPUID exposes.
    /// The host save and scrub mask is intentionally independent.
    pub fn restrict(&mut self, mask: u64) -> Result<()> {
        if self.loads != 0 || mask & !self.offered != 0 || self.xcr0 & !mask != 0 {
            return Err(Error::HostState);
        }
        self.offered = mask;
        Ok(())
    }

    pub fn scrub_export(&self, area: &mut [u8]) {
        self.layout.scrub(self.profile, area);
    }

    pub fn uses_xsaves(&self) -> bool { self.profile == Profile::Amx }

    pub fn xfd(&self) -> (u64, u64) { (self.xfd, self.xfd_err) }

    pub fn set_xfd(&mut self, msr: u32, value: u64) -> bool {
        if self.profile != Profile::Amx || value & !TILEDATA != 0 { return false; }
        match msr {
            XFD => self.xfd = value,
            XFD_ERR => self.xfd_err = value,
            _ => return false,
        }
        true
    }

    pub fn xcr0(&self) -> u64 {
        self.xcr0
    }

    /// Make `value` the guest's XCR0, for an XSETBV of it the run loop
    /// performs -- if it is one a CPU offering [`offered`] takes: the x87 in
    /// it, AVX only with SSE, PKRU with anything, and nothing else. False
    /// otherwise, the XCR0 as it was: the #GP a CPU raises. What an entry
    /// makes XCR0 is never anything this did not take, so no XSETBV of the
    /// host's faults.
    pub fn set_xcr0(&mut self, value: u64) -> bool {
        let valid = xstate::valid_xcr0(value, self.offered);
        if valid {
            // Reload the full saved image after widening a wide-profile
            // XCR0, including lanes disabled during earlier entries.
            if self.profile != Profile::Legacy && value & !self.xcr0 != 0 {
                self.id = owner_id();
            }
            self.xcr0 = value;
        }
        valid
    }

    /// How many of its entries put its registers back into a CPU that held
    /// another's: for a report, and for the guest that shows them kept.
    pub fn loads(&self) -> u64 {
        self.loads
    }

    /// Its registers as its last exit saved them -- the area in XSAVE's
    /// standard form, its legacy region, header and AVX's component -- and
    /// its PKRU: for a VM's state.
    pub fn area(&self) -> (&[u8], u32) {
        (self.area.bytes(), self.pkru)
    }

    /// Make `area`, `xcr0` and `pkru` the guest's -- a VM's state restored --
    /// if they are what a save on a CPU like this one could have left: the
    /// area as long as this one's, its header's XSTATE_BV naming nothing
    /// past the x87, SSE and AVX and the rest of the header zero -- the
    /// standard form, which XRSTOR takes -- its MXCSR no bit this CPU's
    /// MXCSR_MASK keeps clear, and an XCR0 [`set_xcr0`] takes. False
    /// otherwise, nothing changed: an XRSTOR or FXRSTOR of an area that is
    /// not so faults, in the host, at the guest's next entry.
    ///
    /// The registers are this guest's under a number they were never known
    /// by, so that no CPU that held its old ones is taken to hold these.
    ///
    /// [`set_xcr0`]: GuestFp::set_xcr0
    pub fn import(&mut self, area: &[u8], xcr0: u64, pkru: u32, xfd: u64, err: u64) -> bool {
        if !self.layout.valid(self.profile, self.offered, area, mxcsr_mask(), xfd, err)
            || !xstate::valid_xcr0(xcr0, self.offered) || (pkru != 0 && self.offered & XCR0_PKRU == 0) {
            return false;
        }
        self.area.bytes_mut().copy_from_slice(area);
        self.xfd = xfd;
        self.xfd_err = err;
        self.xcr0 = xcr0;
        self.pkru = pkru;
        self.id = owner_id();
        true
    }

    /// Whether CPU `cpu` can run the guest under its XCR0: one the CPU
    /// switches every component of -- the x87 alone on a CPU without XSAVE.
    /// Asked with interrupts off on `cpu`, before anything of the entry is
    /// done.
    ///
    /// A guest on a CPU that switches PKRU has its own whatever its XCR0
    /// says; on one that does not, its CPUID offers no PKU, its CR4.PKE is
    /// refused, and it has no WRPKRU.
    pub fn entry(&self, cpu: u32) -> Option<Entry> {
        let fits = match mask(cpu) {
            0 => self.offered == 0 && self.xcr0 == XCR0_X87,
            m => (self.xcr0 | self.offered) & !m == 0,
        };
        if !fits { return None; }
        kcore::simd::guest::entry(cpu, self.id)
    }

    /// Put the guest's registers into CPU `cpu`, unless they are there from
    /// its last exit there already, and its XCR0 into XCR0.
    ///
    /// # Safety
    /// On `cpu`, the extension on, interrupts off continuously from
    /// [`GuestFp::entry`] through [`GuestFp::save`]. Pass that entry's
    /// decision with no intervening host use of the vector registers.
    pub unsafe fn load(&mut self, cpu: u32, entry: Entry) {
        let mask = mask(cpu);
        if self.profile == Profile::Amx {
            // SAFETY: this profile requires XFD and tile data on every CPU.
            // XFD must permit XRSTOR even when the guest has disabled tiles.
            unsafe {
                self.host_xfd = cpu::rdmsr(XFD);
                self.host_err = cpu::rdmsr(XFD_ERR);
                cpu::wrmsr(XFD, 0);
                cpu::wrmsr(XFD_ERR, self.xfd_err);
            }
        }
        if entry == Entry::Restore {
            if mask == 0 {
                let area = self.area.bytes().as_ptr();
                unsafe { asm!("fxrstor64 [{}]", in(reg) area, options(nostack, preserves_flags)) };
            } else {
                /* Under XCR0 the whole of what this CPU switches through the
                 * area, the guest's own state or the initial one in every
                 * register of it. A component the area says it holds that
                 * this CPU does not switch would be a #GP: no save on this
                 * CPU sets one, and it is none the guest can reach here. */
                let area_mask = (mask & AREA_COMPONENTS) | self.profile.extra();
                unsafe { set_xcr0(area_mask) };
                let area = self.area.bytes().as_ptr();
                unsafe {
                    asm!("xrstor64 [{}]", in(reg) area, in("eax") area_mask as u32,
                         in("edx") (area_mask >> 32) as u32, options(nostack, preserves_flags));
                }
                if mask & XCR0_PKRU != 0 {
                    /* CR4.PKE is set for this CPU (`on`), and ECX and EDX 0
                     * are what WRPKRU wants of them. */
                    unsafe { asm!("wrpkru", in("eax") self.pkru, in("ecx") 0, in("edx") 0, options(nostack, nomem)) };
                }
            }
            /* The guest's registers are in `cpu` now -- put there just
             * above, on `cpu`, interrupts off since this load began, as the
             * caller holds them until the save after the exit. */
            unsafe { kcore::simd::guest::registers_loaded(cpu, self.id) };
            self.loads += 1;
        }
        if mask != 0 {
            unsafe { set_xcr0(self.xcr0) };
        }
        if self.profile == Profile::Amx {
            // SAFETY: the only writable XFD bit is XTILEDATA.
            unsafe { cpu::wrmsr(XFD, self.xfd) };
        }
    }

    /// Take the guest's registers back out of CPU `cpu` after its exit: what
    /// its XCR0 names of the area's, which is all of those it can have
    /// changed -- by FXSAVE where that is the x87 alone, since the SSE
    /// registers are the guest's to use whatever its XCR0 says, and an XSAVE
    /// under it would leave them out -- and its PKRU, where the CPU switches
    /// it, which its WRPKRU changes whatever its XCR0 says.
    ///
    /// # Safety
    /// On `cpu`, interrupts off since the [`GuestFp::load`] before the entry,
    /// and nothing since then has written XCR0.
    pub unsafe fn save(&mut self, cpu: u32) {
        let mask = mask(cpu);
        let xsave = mask != 0;
        if self.profile == Profile::Amx {
            // A hardware #NM is delivered directly to the guest. Keep the
            // error until its handler clears it, even over intervening exits.
            unsafe {
                self.xfd_err = cpu::rdmsr(XFD_ERR) & TILEDATA;
                cpu::wrmsr(XFD, 0);
                cpu::wrmsr(XFD_ERR, self.host_err);
            }
        }
        let area = self.area.bytes_mut().as_mut_ptr();
        if xsave && self.xcr0 & (XCR0_SSE | xstate::TILES) != 0 {
            /* What its XCR0 names of the area's: not PKRU, which XSAVE would
             * write past the area, at its own offset. */
            let rfbm = self.xcr0 & (AREA_COMPONENTS | self.profile.extra());
            unsafe {
                asm!("xsave64 [{}]", in(reg) area, in("eax") rfbm as u32, in("edx") (rfbm >> 32) as u32,
                     options(nostack, preserves_flags));
            }
        }
        // SSE instructions still work without XCR0.SSE. A guest may
        // enable the tile pair independently, in which case do both.
        if !xsave || self.xcr0 & XCR0_SSE == 0 {
            unsafe { asm!("fxsave64 [{}]", in(reg) area, options(nostack, preserves_flags)) };
            if xsave {
                /* What FXSAVE wrote is what XRSTOR is to take for these two. */
                let bv = self.area.xstate_bv();
                self.area.set_xstate_bv(bv | XCR0_X87 | XCR0_SSE);
            }
        }
        if mask & XCR0_PKRU != 0 {
            /* CR4.PKE is set for this CPU (`on`), and ECX 0 is what RDPKRU
             * wants of it. */
            let pkru: u32;
            unsafe { asm!("rdpkru", out("eax") pkru, in("ecx") 0, out("edx") _, options(nostack, nomem)) };
            self.pkru = pkru;
        }
        if self.profile == Profile::Amx {
            unsafe { cpu::wrmsr(XFD, self.host_xfd) };
        }
    }
}
