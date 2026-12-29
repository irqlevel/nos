//! AMD-V: what the CPU says about it, and turning it on for one CPU.
//!
//! SVM is the backend written first, for a reason that is about the dev loop
//! rather than the hardware: QEMU's TCG emulates SVM, nested paging
//! included, and emulates no VMX at all -- so on a Mac, where the x86 kernel
//! runs under TCG, AMD-V is the only extension a guest can be brought up on
//! at all. It is also the simpler of the two: the VMCB is a plain structure
//! in memory, with none of `vmread`/`vmwrite`'s ceremony, and the one AMD
//! machine this kernel runs on (the Hetzner AX41) is a real target.

use core::arch::{asm, naked_asm};
use core::mem::offset_of;
use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};

use kcore::dma::DmaBuffer;
use kcore::percpu::ConstInit;

use super::cpu;
use super::fp::GuestFp;
use super::msrs::GuestMsrs;
use crate::{Error, Result};

pub mod vmcb;

pub use vmcb::{Vmcb, VmcbPage};

/* CPUID.8000_0001:ECX -- is there an SVM at all. */
pub const CPUID_EXT_FEATURES: u32 = 0x8000_0001;
pub const ECX_SVM: u32 = 1 << 2;

/* CPUID.8000_000A: the revision (EAX[7:0]), how many ASIDs (EBX), and what
   of SVM this part has (EDX). */
pub const CPUID_SVM: u32 = 0x8000_000A;

pub const NP: u32 = 1 << 0;
pub const LBR_VIRT: u32 = 1 << 1;
pub const SVM_LOCK: u32 = 1 << 2;
pub const NRIP_SAVE: u32 = 1 << 3;
pub const TSC_RATE_MSR: u32 = 1 << 4;
pub const VMCB_CLEAN: u32 = 1 << 5;
pub const FLUSH_BY_ASID: u32 = 1 << 6;
pub const DECODE_ASSISTS: u32 = 1 << 7;
pub const PAUSE_FILTER: u32 = 1 << 10;
pub const PAUSE_THRESHOLD: u32 = 1 << 12;
pub const AVIC: u32 = 1 << 13;
pub const VMSAVE_VIRT: u32 = 1 << 15;
pub const VGIF: u32 = 1 << 16;
/// `vmrun` loads the guest's IA32_SPEC_CTRL from the VMCB (`Save::spec_ctrl`)
/// and the `#vmexit` puts the host's back. As AMD describes it, the setting
/// in effect while the guest runs is the VMCB's value OR-ed with what the
/// host's MSR held -- not the VMCB's alone; the host's STIBP is OR-ed into
/// the VMCB's value all the same (`spec`), so that it holds whichever way a
/// CPU combines them.
pub const V_SPEC_CTRL: u32 = 1 << 20;

/// The features worth a line in a report, and why each matters here. The
/// ones with no note are read out and not yet used; they are in the list so
/// that a machine's report says what it could have been given.
pub const REPORTED: &[(u32, &str, &str)] = &[
    (NP, "nested paging", "guest physical addresses translated by the CPU"),
    (NRIP_SAVE, "next-RIP save", "where an intercepted instruction ends"),
    (DECODE_ASSISTS, "decode assists", ""),
    (FLUSH_BY_ASID, "flush by ASID", ""),
    (VMCB_CLEAN, "VMCB clean bits", ""),
    (VMSAVE_VIRT, "virtual VMSAVE", ""),
    (VGIF, "virtual GIF", ""),
    (AVIC, "AVIC", ""),
    (PAUSE_FILTER, "pause filter", ""),
    (SVM_LOCK, "SVM lock", ""),
];

pub const MSR_EFER: u32 = 0xC000_0080;
pub const EFER_SVME: u64 = 1 << 12;

pub const MSR_VM_CR: u32 = 0xC001_0114;
pub const VM_CR_LOCK: u64 = 1 << 3;
pub const VM_CR_SVMDIS: u64 = 1 << 4;

pub const MSR_VM_HSAVE_PA: u32 = 0xC001_0117;

/// What this CPU says about its SVM.
#[derive(Clone, Copy)]
pub struct Caps {
    /// CPUID.8000_000A:EAX[7:0] -- 1 on everything that exists.
    pub revision: u32,
    /// How many address space identifiers a guest may be given. ASID 0 is
    /// the host's, so one guest needs two.
    pub asids: u32,
    /// CPUID.8000_000A:EDX, the bits above.
    pub features: u32,
    /// `VM_CR` as it reads now: whether firmware left SVM on.
    pub vm_cr: u64,
}

impl Caps {
    /// None when the CPU has no SVM -- which is the only state in which the
    /// SVM MSRs must not be read, since reading one a CPU does not have is a
    /// #GP and this kernel's #GP handler panics.
    pub fn probe() -> Option<Self> {
        if cpu::cpuid(CPUID_EXT_FEATURES)?.ecx & ECX_SVM == 0 {
            return None;
        }
        let r = cpu::cpuid(CPUID_SVM)?;
        /* Both MSRs exist on any part that reports SVM in CPUID. */
        let vm_cr = unsafe { cpu::rdmsr(MSR_VM_CR) };
        Some(Self {
            revision: r.eax & 0xFF,
            asids: r.ebx,
            features: r.edx,
            vm_cr,
        })
    }

    #[inline]
    pub fn has(&self, feature: u32) -> bool {
        self.features & feature != 0
    }

    /// Firmware turned SVM off. `SVM_LOCK` says whether it can be turned
    /// back on with the key MSR at all -- without it, nothing but a reset
    /// and a different BIOS setting will do.
    pub fn firmware_disabled(&self) -> bool {
        self.vm_cr & VM_CR_SVMDIS != 0
    }

    /// Whether a guest can be run on this CPU, and what is missing when it
    /// cannot.
    pub fn usable(&self) -> Result<()> {
        if self.firmware_disabled() {
            return Err(Error::FirmwareDisabled);
        }
        if !self.has(NP) {
            return Err(Error::NoNestedPaging);
        }
        if self.asids < 2 {
            /* ASID 0 is the host's; a guest needs one of its own. No part
             * that exists says this, but a CPU that did would fail at the
             * first vmrun rather than here. */
            return Err(Error::EnableFailed);
        }
        Ok(())
    }
}

/// Turn SVM on for the CPU this runs on.
///
/// # Safety
/// Runs on the CPU it is turning SVM on for -- so with preemption off, or
/// from that CPU's own IPI handler -- and `host_area_phys` is a page that
/// stays allocated, and is touched by nothing else, until [`disable`] runs
/// on that same CPU. It is where `vmrun` puts the host's own state before it
/// takes the CPU away, and where `#vmexit` gets it back from: freeing it
/// under a running guest loses the host.
pub unsafe fn enable(host_area_phys: u64) -> Result<()> {
    if unsafe { cpu::rdmsr(MSR_VM_CR) } & VM_CR_SVMDIS != 0 {
        return Err(Error::FirmwareDisabled);
    }

    let efer = unsafe { cpu::rdmsr(MSR_EFER) };
    unsafe { cpu::wrmsr(MSR_EFER, efer | EFER_SVME) };
    unsafe { cpu::wrmsr(MSR_VM_HSAVE_PA, host_area_phys) };

    /* EFER.SVME reads back as zero on a CPU that would not take it, and
     * says so here rather than at the first vmrun -- which is an
     * undefined-opcode fault, in a kernel whose handler panics. The error
     * path gives back what it took: the caller is about to free that page,
     * and the CPU must not be left naming it. */
    if !enabled() {
        unsafe { cpu::wrmsr(MSR_VM_HSAVE_PA, 0) };
        return Err(Error::EnableFailed);
    }
    /* The host's x87, SSE and AVX control bits as every entry wants them,
     * once, and IA32_XSS out of a guest's XSAVES's reach (`super::fp`);
     * what the CPU holds in TSC_AUX, for the entries to load over
     * (`super::msrs`); and what keeps a guest's speculation off the host's
     * (`super::spec`). */
    unsafe { super::fp::on(true) };
    unsafe { super::msrs::on() };
    unsafe { super::spec::on(false) };
    Ok(())
}

/// Turn it off again, on the CPU this runs on.
///
/// # Safety
/// Runs on the CPU it is turning SVM off for, and no guest is running there:
/// a `vmrun` after this faults. The host save area may be freed once this
/// has returned.
pub unsafe fn disable() {
    /* What `enable` set for the entries: nothing, on a CPU it never ran on. */
    unsafe { super::spec::off() };
    unsafe { super::msrs::off() };
    unsafe { super::fp::off() };
    /* KVM's order: the address, then the enable bit. Either order has a
     * window -- SVM on with no save area, or SVM off still naming the page
     * -- and neither matters, because this runs with interrupts off and
     * nothing executes `vmrun` in it. What matters is the state on return:
     * SVM off and the page named nowhere, so the caller may free it. */
    unsafe { cpu::wrmsr(MSR_VM_HSAVE_PA, 0) };
    let efer = unsafe { cpu::rdmsr(MSR_EFER) };
    if efer & EFER_SVME == 0 {
        return;
    }

    /* GIF to 1 before SVM goes: with it clear, INIT and NMI stay blocked,
     * and `stgi` is an undefined opcode once SVME is off, so after this
     * there would be no way to set it. The run stub clears GIF only for its
     * own length and sets it again before it returns, and this runs from an
     * IPI, which the stub's clear GIF holds off -- so it finds GIF set. It
     * sets it anyway, so that the off switch stays right whatever the run
     * loop comes to do. */
    unsafe { asm!("stgi", options(nomem, nostack)) };
    unsafe { cpu::wrmsr(MSR_EFER, efer & !EFER_SVME) };
}

/// Whether SVM is on for the CPU this runs on. EFER exists on every x86-64
/// CPU -- it is how long mode was turned on -- so this is sound anywhere.
pub fn enabled() -> bool {
    let efer = unsafe { cpu::rdmsr(MSR_EFER) };
    efer & EFER_SVME != 0
}

/// The host save area this CPU was given, or 0: what `VM_HSAVE_PA` holds.
/// Only on a CPU with SVM, where the MSR exists: what [`Guest::run`] asks,
/// and a `Guest` is made only for a machine CPUID says has SVM.
fn host_area() -> u64 {
    unsafe { cpu::rdmsr(MSR_VM_HSAVE_PA) }
}

/// The guest's general-purpose registers that neither `vmrun` nor
/// `#vmexit` touches: every one but RAX and RSP, which live in the VMCB's
/// save area. The run stub loads them on the way in and stores them on the
/// way out.
#[repr(C)]
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub struct GuestRegs {
    pub rbx: u64,
    pub rcx: u64,
    pub rdx: u64,
    pub rsi: u64,
    pub rdi: u64,
    pub rbp: u64,
    pub r8: u64,
    pub r9: u64,
    pub r10: u64,
    pub r11: u64,
    pub r12: u64,
    pub r13: u64,
    pub r14: u64,
    pub r15: u64,
}

/// The I/O and MSR permission maps a guest runs under: a set bit is an
/// access the host hears of. Every port is intercepted -- a port the guest
/// reached directly would be one of the host's devices -- and every MSR but
/// the three of [`super::PASSTHROUGH_MSRS`], the guest's own bases, which
/// the stub's `vmsave` after `#vmexit` and `vmload` before `vmrun` carry
/// between the CPU and the guest's VMCB: what the guest wrote is in the save
/// area at every exit, and nothing of the host's is reachable through them.
/// There is no way to clear any other bit, on purpose: an MSR the guest
/// reached directly is the host's CPU.
pub struct Permissions {
    iopm: DmaBuffer,
    msrpm: DmaBuffer,
}

/// The MSR permission map: two bits an MSR, read then write, in three 2 KiB
/// ranges -- 0..0x1FFF, 0xC0000000..0xC0001FFF at 0x800, 0xC0010000.. at
/// 0x1000 -- and everything outside them intercepted whatever the map says.
const MSRPM_HIGH_BASE: u32 = 0xC000_0000;
const MSRPM_HIGH_OFFSET: usize = 0x800;
const MSRPM_BITS_PER_MSR: usize = 2;

impl Permissions {
    /// Every port and every MSR intercepted, but for the guest's own bases.
    pub fn new() -> Result<Self> {
        let pages = |bytes: usize| bytes.div_ceil(kcore::consts::PAGE_SIZE);
        let mut iopm = DmaBuffer::new(pages(vmcb::IOPM_BYTES)).ok_or(Error::NoMemory)?;
        let mut msrpm = DmaBuffer::new(pages(vmcb::MSRPM_BYTES)).ok_or(Error::NoMemory)?;
        iopm.as_mut_slice().fill(0xFF);
        msrpm.as_mut_slice().fill(0xFF);
        for msr in super::PASSTHROUGH_MSRS {
            let bit = (msr - MSRPM_HIGH_BASE) as usize * MSRPM_BITS_PER_MSR;
            /* The read bit and the write bit beside it. */
            msrpm.as_mut_slice()[MSRPM_HIGH_OFFSET + bit / 8] &= !(0b11 << (bit % 8));
        }
        Ok(Self { iopm, msrpm })
    }
}

/// The intercepts every guest runs with, whatever else its VMCB asks for:
/// what keeps the host's CPU the host's. [`Guest::run`] sets them on every
/// entry, so the policy above this crate -- which exits a guest makes, how
/// it starts -- can be wrong about the guest without being wrong about the
/// host.
///
/// - INTR, NMI, SMI, INIT: the host's interrupts end the guest's turn and are
///   taken by the host, with the host's state back.
/// - SHUTDOWN: a guest's triple fault would otherwise shut the CPU down.
/// - IOIO_PROT, MSR_PROT: without them every port and every MSR is the
///   guest's, whatever the maps say.
/// - INVD: invalidating the caches without writing them back loses the
///   host's dirty lines.
/// - INVLPGA: flushes another address space's TLB entries.
/// - VMRUN: `vmrun` refuses a VMCB without it.
/// - VMLOAD, VMSAVE: executed by a guest without virtual VMLOAD they take a
///   host physical address.
/// - STGI, CLGI: the physical GIF, which masks every interrupt the host has.
/// - SKINIT: reinitialises the CPU into a secure loader.
/// - XSETBV: XCR0 is the CPU's, and `vmrun` does not switch it.
/// - HLT, MWAIT, MWAIT armed: a guest never idles a thread of the host's
///   itself. A thread that idles switches its core between its SMT modes,
///   and on Zen 1 and 2 a `ret` on the other thread may then be predicted
///   from what the idling one left in the return stack (SMT_RSB) -- a
///   guest's, if the guest idled it; the host's, refilled at the exit,
///   when the host does (`super::spec`).
/// - #DB and #AC: a guest can make delivering either raise it again --
///   a data breakpoint on the stack its own #DB frame is pushed to, an #AC
///   handler whose frame is misaligned -- and the CPU then loops inside the
///   delivery, where no instruction ever ends and so no interrupt, NMI
///   included, is ever taken: the host has lost the CPU (CVE-2015-8104,
///   CVE-2015-5307). Intercepted, each is an exit, and giving it back to
///   the guest is the policy's to do.
/// - #MC: a machine check is the host's to know of. An intercepted one is
///   not delivered to the host by the CPU, so `run` raises it itself.
/// - CR4 writes, and CR4.MCE: with MCE clear a machine check is no
///   exception but a shutdown -- the guest's triple fault, as the exit has
///   it -- and the host never hears of it. So the CR4 the guest runs with
///   keeps MCE whatever the VMCB says, and the guest cannot clear it in the
///   register itself: a write is an exit. What the guest believes CR4 holds
///   is the policy's to keep, and to answer its reads with.
/// - DR0-DR3, read and written: the four breakpoint addresses are the CPU's
///   -- `vmrun` switches DR6 and DR7, not them -- so a guest would read
///   whatever the last guest on the CPU left there, and a breakpoint it set
///   would be moved by the next guest's write, or left behind when its vCPU
///   moved to another CPU. A guest's are its own instead
///   ([`Guest::debug_addrs`]), made the CPU's before each of its entries,
///   and its `mov`s of them are the policy's to answer from there.
///
/// And what the CPU would otherwise do on its own at physical addresses the
/// VMCB names -- AVIC's backing page and tables, SEV's state, virtual
/// VMSAVE -- is off, until this crate owns the pages it would take.
const HOST_MISC1: u32 = vmcb::intercept::misc1::INTR
    | vmcb::intercept::misc1::NMI
    | vmcb::intercept::misc1::SMI
    | vmcb::intercept::misc1::INIT
    | vmcb::intercept::misc1::INVD
    | vmcb::intercept::misc1::INVLPGA
    | vmcb::intercept::misc1::IOIO_PROT
    | vmcb::intercept::misc1::MSR_PROT
    | vmcb::intercept::misc1::SHUTDOWN
    | vmcb::intercept::misc1::HLT
    /* The host's performance counters, as VT-x requires its RDPMC exit
     * (`Refusal::Controls`): kept here, on this side of the crate line,
     * not left to the policy to remember */
    | vmcb::intercept::misc1::RDPMC;
/* WBINVD -- the host's dirty lines -- MONITOR with MWAIT, and RDPRU (the
 * host's MPERF and APERF): what VT-x's side requires of every guest as the
 * host's to lose, required here too. */
const HOST_MISC2: u32 = vmcb::intercept::misc2::VMRUN
    | vmcb::intercept::misc2::VMLOAD
    | vmcb::intercept::misc2::VMSAVE
    | vmcb::intercept::misc2::STGI
    | vmcb::intercept::misc2::CLGI
    | vmcb::intercept::misc2::SKINIT
    | vmcb::intercept::misc2::XSETBV
    | vmcb::intercept::misc2::MWAIT
    | vmcb::intercept::misc2::MWAIT_ARMED
    | vmcb::intercept::misc2::WBINVD
    | vmcb::intercept::misc2::MONITOR
    | vmcb::intercept::misc2::RDPRU;
pub const VECTOR_DB: u32 = 1;
pub const VECTOR_AC: u32 = 17;
pub const VECTOR_MC: u32 = 18;
const HOST_EXCEPTIONS: u32 = (1 << VECTOR_DB) | (1 << VECTOR_AC) | (1 << VECTOR_MC);
const HOST_CR: u32 = vmcb::intercept::cr::WRITE_CR4;
const HOST_DR: u32 = vmcb::intercept::dr::READ_DR0_3 | vmcb::intercept::dr::WRITE_DR0_3;

/// CR4.LA57: five levels of page table.
const CR4_LA57: u64 = 1 << 12;
/// CR4.MCE: a machine check an exception, not a shutdown.
const CR4_MCE: u64 = 1 << 6;

/// Why a guest was not entered on `cpu`, the CPU the entry found itself on.
#[derive(Clone, Copy, Debug)]
pub enum NotRun {
    /// The extension is not on there -- or is on with a host save area this
    /// hypervisor did not give it.
    Off { cpu: u32 },
    /// It translates with five levels of page table. Under AMD-V a nested
    /// table is walked in the host's own paging mode, and the one this
    /// hypervisor builds has four: walked as five, its top level would be
    /// taken for a fifth and the guest's own memory for the last -- a guest
    /// choosing its own host physical addresses. Under VT-x an EPT's walk
    /// length is its own, the EPTP's, and the refusal stands there only
    /// because no five-level host has run a guest here. Nothing in this
    /// kernel turns LA57 on; this is where that would be found out, not a
    /// guest.
    FiveLevelPaging { cpu: u32 },
    /// Another CPU kicked the vCPU on its way in ([`Kick`]): something is
    /// waiting for the guest that the caller is to hand over first. Nothing
    /// was entered and the VMCB is as it was.
    Kicked { cpu: u32 },
    /// The CPU refused to drop what it had cached through the guest's
    /// nested table (VMX's INVEPT), which has to happen before the guest's
    /// first entry on a CPU. It cannot, on a CPU that said it had the
    /// instruction; a guest is not entered over translations that may be
    /// another's.
    Flush { cpu: u32 },
    /// The CPU -- or the hypervisor under this one -- will not take a VT-x
    /// control the host needs to keep the guest off what is the host's: an
    /// exit for its interrupts, its ports, its CR8, its debug registers, a
    /// WBINVD, or the switch of EFER, the PAT and DR7. `field` names the
    /// control field and `missing` the bits it lacks; nothing was entered.
    Controls { cpu: u32, field: &'static str, missing: u32 },
    /// The guest's XCR0 names a component of the x87, SSE and AVX state this
    /// CPU does not switch (`super::fp`): taken on a CPU that does, of a
    /// host whose CPUs are not alike. Loaded here it would be a #GP in the
    /// host, or a register of another guest's in this one's reach; nothing
    /// was entered.
    Xstate { cpu: u32, xcr0: u64 },
}

pub use super::kick::Kick;

/// A nested page table as an entry needs it: the physical address of its
/// top level, and an identity no other table ever has -- nor this one, once
/// anything it translated has changed.
#[derive(Clone, Copy, Debug)]
pub struct Nested {
    pub root: u64,
    pub id: u64,
}

/// A CPU's address space identifiers.
///
/// The TLB tags every translation a guest makes with the ASID it ran under,
/// and keeps it until something flushes it. So an ASID handed to a second
/// guest while the first one's translations are still there hands the
/// second guest the first one's memory -- and one handed out again after
/// its guest has gone hands out pages that are back with the host. Every
/// entry used to flush the whole TLB for that reason: always right, and
/// every exit cost the guest its translations and the host its own.
///
/// What is done instead: each CPU hands its ASIDs out one at a time, each
/// at most once a *generation*, and a generation ends -- when they run out
/// -- with a flush of every entry of every ASID, at that CPU's next entry
/// into any guest. A guest keeps its ASID, and its translations with it,
/// only while it keeps entering on the CPU, in the generation and over the
/// nested table it was given it for ([`AsidTag`]); anything else and it is
/// given the next one. So no ASID is live for two guests, or for a guest
/// and one that has gone, without a flush in between. And every CPU begins
/// run out, each time the module is loaded, so that nothing an earlier
/// load's guests left in a TLB is there for this one's.
///
/// Touched only by [`Guest::run`], on its own CPU with interrupts off: the
/// CPU's own, in its [`super::Entries`].
pub(super) struct Asids {
    /// 0 until the CPU first hands one out: no guest's tag has it.
    generation: u64,
    /// The next to hand out; past `max`, the generation is over.
    next: u32,
    /// The most there are: one less than the count CPUID gives, since the
    /// host's is 0. Read when the first generation begins.
    max: u32,
    /// The flush that ends a generation has not happened yet, and every
    /// entry here asks for it until one has -- not only the entry that ran
    /// out, since the CPU flushes nothing for an entry it refuses.
    flush: bool,
}

impl ConstInit for Asids {
    /* Run out: the first entry hands out the first ASID of a generation,
     * with the flush that begins it. */
    const INIT: Self = Asids { generation: 0, next: 1, max: 0, flush: false };
}

/// Where a guest's ASID came from: the CPU and the generation it was handed
/// out in, and the nested table it translates through.
#[derive(Clone, Copy)]
struct AsidTag {
    cpu: u32,
    generation: u64,
    table: u64,
    asid: u32,
}

/// Fewer ASIDs than the CPU has, while any [`AsidLimit`] lives; 0 for none.
static ASID_LIMIT: AtomicU32 = AtomicU32::new(0);
static ASID_LIMITERS: AtomicU32 = AtomicU32::new(0);

impl Asids {
    /// The ASID a guest with `tag` enters under on `cpu`, over the table
    /// `table`, and the TLB control of that entry -- or None when the CPU
    /// has no ASID to give.
    fn assign(&mut self, tag: &mut Option<AsidTag>, cpu: u32, table: u64) -> Option<(u32, u8)> {
        let asid = match *tag {
            Some(t) if t.cpu == cpu && t.generation == self.generation && t.table == table => t.asid,
            _ => {
                let limit = ASID_LIMIT.load(Ordering::Relaxed);
                let max = if limit != 0 { self.max.min(limit) } else { self.max };
                if self.next > max {
                    /* Asked of this CPU itself, every generation: two CPUs
                     * of one machine could differ, and it is cheap once
                     * every few thousand guests. The host's ASID is 0, so a
                     * CPU with fewer than two has nothing to give. */
                    self.max = cpu::cpuid(CPUID_SVM)?.ebx.checked_sub(1).filter(|m| *m != 0)?;
                    self.generation += 1;
                    self.next = 1;
                    self.flush = true;
                }
                let asid = self.next;
                self.next += 1;
                *tag = Some(AsidTag { cpu, generation: self.generation, table, asid });
                asid
            }
        };
        Some((asid, if self.flush { vmcb::tlb::FLUSH_ALL } else { vmcb::tlb::NOTHING }))
    }

    /// After an entry with TLB control `control`: the generation's flush is
    /// done once the CPU has taken an entry that asked for it.
    fn entered(&mut self, control: u8, exit_code: u64) {
        if control == vmcb::tlb::FLUSH_ALL && exit_code != vmcb::exit::INVALID {
            self.flush = false;
        }
    }
}

/// The CPU this runs on, and its ASID generation: how many times it has run
/// out, 0 before it first handed one out. For a test.
pub fn asid_generation() -> Option<(u32, u64)> {
    super::ENTRIES.with(|e, cpu| (cpu as u32, e.asids.generation))
}

/// No more than `n` ASIDs handed out a generation, for as long as this
/// lives: what a test takes to end a generation every few guests, the end
/// of one being where a missing flush would show. More flushes is all it
/// can cause -- the limit only brings the end of a generation nearer.
pub struct AsidLimit(());

impl AsidLimit {
    pub fn new(n: u32) -> Self {
        ASID_LIMITERS.fetch_add(1, Ordering::AcqRel);
        ASID_LIMIT.store(n.max(1), Ordering::Relaxed);
        AsidLimit(())
    }
}

impl Drop for AsidLimit {
    fn drop(&mut self) {
        if ASID_LIMITERS.fetch_sub(1, Ordering::AcqRel) == 1 {
            ASID_LIMIT.store(0, Ordering::Relaxed);
        }
    }
}

/// What a CPU's DR0-DR3 hold: the four the last guest's entry there made
/// them, or None until one has since the module was loaded -- what was
/// there before is nothing this load knows. One for both extensions, since
/// a CPU runs guests under one of them.
///
/// It stays true from one entry to the next because nothing else writes
/// them: nothing in this kernel has a `mov` to a debug register but
/// [`cpu::write_debug_addr`], called from here alone; a guest's own `mov`s
/// to them are intercepted (`HOST_DR` under AMD-V, every `mov` of a debug
/// register under VT-x); and neither `vmrun` and `#vmexit` nor a VM entry
/// and exit touches them. So an entry writes only the ones the guest's
/// differ in -- none at all for a guest that never sets a breakpoint, on a
/// CPU whose last guest never did either -- where writing all four, each of
/// them a serializing instruction, would cost every entry.
///
/// Touched only by either `Guest::run`, on its own CPU with interrupts
/// off: the CPU's own, in its [`super::Entries`].
pub(super) struct LoadedDebugAddrs(Option<[u64; 4]>);

impl ConstInit for LoadedDebugAddrs {
    const INIT: Self = LoadedDebugAddrs(None);
}

impl LoadedDebugAddrs {
    /// Make this CPU's DR0-DR3 `want`, a guest's own, before its entry: the
    /// breakpoints its DR7 enables are armed here once the entry loads that
    /// DR7.
    ///
    /// # Safety
    /// As [`cpu::write_debug_addr`]: the host's DR7 enables no breakpoint --
    /// nothing in this kernel writes it, and `#vmexit` and a VM exit both
    /// leave it with all four off.
    pub(super) unsafe fn load(&mut self, want: &[u64; 4]) {
        let have = self.0;
        let differs = |n: usize| have.map_or(true, |h| h[n] != want[n]);
        unsafe {
            if differs(0) {
                cpu::write_debug_addr::<0>(want[0]);
            }
            if differs(1) {
                cpu::write_debug_addr::<1>(want[1]);
            }
            if differs(2) {
                cpu::write_debug_addr::<2>(want[2]);
            }
            if differs(3) {
                cpu::write_debug_addr::<3>(want[3]);
            }
        }
        self.0 = Some(*want);
    }
}

/// Where an entry's time goes, in time-stamp counter ticks summed over the
/// entries made while it was asked for: the checks and the ASID, before
/// anything is switched; the guest's x87, SSE and AVX registers put in;
/// `vmrun` to `#vmexit`, the stub's VMSAVE and VMLOAD on either side and
/// whatever the guest ran included; and the registers taken back out. For a
/// benchmark, which turns it on for one guest.
#[derive(Clone, Copy, Default, Debug)]
pub struct Profile {
    pub entries: u64,
    pub checks: u64,
    pub switch_in: u64,
    pub world: u64,
    pub switch_out: u64,
    /// VT-x only, 0 here: the shadow written into the VMCS before the
    /// switch, and the exit and the guest's state read out of it after --
    /// the `vmwrite`s and `vmread`s, which a VMCB does not have.
    pub sync_in: u64,
    pub sync_out: u64,
}

/// The last entry's world switch as the cycle counter saw it -- read just
/// before `vmrun` (VT-x's `vmlaunch` or `vmresume`) and just after its exit,
/// with interrupts off -- and the exit of the entry before it: what an
/// `hv_exit` record's times are made of (`hv::tp`). Taken only while that
/// event is on, or a [`Profile`] is asked for; all 0 for an entry that was
/// not timed, and `before` 0 when the one before it was not.
#[derive(Clone, Copy, Default, Debug)]
pub struct Run {
    pub entered: u64,
    pub exited: u64,
    pub before: u64,
}

impl Run {
    /// Make `self` the run after it, entered and exited at those counts
    /// when timed; and when not, none -- so that the next one timed has no
    /// `before` from before the gap. Off and already none, a load and a
    /// branch, as the rest of the trace's sites are.
    #[inline(always)]
    pub fn next(&mut self, timed: bool, entered: u64, exited: u64) {
        if timed {
            *self = Run { entered, exited, before: self.exited };
        } else if self.exited != 0 {
            *self = Run::default();
        }
    }
}

/// Whether an entry is to be timed: a profile asked for, or the trace's
/// `hv_exit` on -- a load and a branch when it is not.
#[inline(always)]
pub fn timed(profile: bool) -> bool {
    profile || kcore::trace::on::<kcore::trace::HvExit>()
}

/// A guest's CPU as SVM keeps it: the VMCB, the registers `vmrun` leaves to
/// software, the page the host's own FS, GS, TR, LDTR and syscall MSRs
/// wait in while the guest runs, the x87, SSE and AVX state and XCR0,
/// TSC_AUX, and the breakpoint addresses.
pub struct Guest {
    vmcb: VmcbPage,
    host: VmcbPage,
    regs: GuestRegs,
    /// Its DR0-DR3: what its `mov`s of them -- each one intercepted,
    /// `HOST_DR` -- read and write, and what the CPU's are made before each
    /// entry. 0 out of reset.
    debug_addrs: [u64; 4],
    /// Its x87, SSE and AVX registers and its XCR0 (`super::fp`).
    fp: GuestFp,
    /// Its TSC_AUX (`super::msrs`).
    msrs: GuestMsrs,
    /// The ASID it last entered under, and where that came from; None until
    /// its first entry.
    asid: Option<AsidTag>,
    /// Flush the whole TLB on every entry, as before there were ASIDs: what
    /// a benchmark compares against.
    flush_always: bool,
    profile: Option<Profile>,
    /// Its last entry's world switch, timed ([`Run`]).
    last_run: Run,
    /// Exits answered inside the entry and entered again past at once
    /// (`super::fast`), since the guest was made.
    answered: u64,
}

impl Guest {
    pub fn new() -> Result<Self> {
        Ok(Self {
            vmcb: VmcbPage::new()?,
            host: VmcbPage::new()?,
            regs: GuestRegs::default(),
            debug_addrs: [0; 4],
            fp: GuestFp::new()?,
            msrs: GuestMsrs::new(),
            asid: None,
            flush_always: false,
            profile: None,
            last_run: Run::default(),
            answered: 0,
        })
    }

    /// Its last entry's world switch, where it was timed ([`Run`]).
    pub fn last_run(&self) -> Run {
        self.last_run
    }

    /// Exits answered inside the entry and entered again past at once
    /// (`super::fast`), since the guest was made.
    pub fn answered(&self) -> u64 {
        self.answered
    }

    /// Time each entry from now on ([`Profile`]), or stop.
    pub fn set_profile(&mut self, on: bool) {
        self.profile = if on { Some(Profile::default()) } else { None };
    }

    pub fn profile(&self) -> Option<Profile> {
        self.profile
    }

    /// The ASID of its last entry, for a report.
    pub fn asid(&self) -> Option<u32> {
        self.asid.map(|t| t.asid)
    }

    /// Enter under a fresh ASID next time: the guest was reset -- its
    /// control registers set by the policy rather than by instructions the
    /// CPU ran, which would have flushed as they went -- and nothing it
    /// translated under the old one is to be used. Always sound: an ASID
    /// never handed out this generation has nothing in the TLB.
    pub fn forget_asid(&mut self) {
        self.asid = None;
    }

    /// Flush the whole TLB on every entry from now on, or stop: always
    /// sound, since a flush takes nothing from a guest but time.
    pub fn set_flush_always(&mut self, on: bool) {
        self.flush_always = on;
    }

    /// The guest's XCR0.
    pub fn xcr0(&self) -> u64 {
        self.fp.xcr0()
    }

    /// Make `value` the guest's XCR0, for its XSETBV the policy performs --
    /// false, and nothing changed, for one a CPU refuses
    /// ([`GuestFp::set_xcr0`]).
    pub fn set_xcr0(&mut self, value: u64) -> bool {
        self.fp.set_xcr0(value)
    }

    /// How many entries put its x87, SSE and AVX registers back into a CPU
    /// that held another guest's.
    pub fn fp_loads(&self) -> u64 {
        self.fp.loads()
    }

    /// Its registers' area and PKRU, as its last exit saved them
    /// (`GuestFp::area`).
    pub fn fp_area(&self) -> (&[u8], u32) {
        self.fp.area()
    }

    /// `GuestFp::import`: a restored guest's registers, checked.
    pub fn import_fp(&mut self, area: &[u8], xcr0: u64, pkru: u32, xfd: u64, err: u64) -> bool {
        self.fp.import(area, xcr0, pkru, xfd, err)
    }

    pub fn fp(&self) -> &GuestFp { &self.fp }
    pub fn fp_mut(&mut self) -> &mut GuestFp { &mut self.fp }

    /// The guest's MSRs the extension does not switch (`super::msrs`): its
    /// TSC_AUX and IA32_SPEC_CTRL, and the IBPBs it asked for.
    pub fn msrs(&self) -> &GuestMsrs {
        &self.msrs
    }

    pub fn msrs_mut(&mut self) -> &mut GuestMsrs {
        &mut self.msrs
    }

    pub fn vmcb(&self) -> &Vmcb {
        self.vmcb.get()
    }

    pub fn vmcb_mut(&mut self) -> &mut Vmcb {
        self.vmcb.get_mut()
    }

    pub fn regs(&self) -> &GuestRegs {
        &self.regs
    }

    pub fn regs_mut(&mut self) -> &mut GuestRegs {
        &mut self.regs
    }

    /// The guest's DR0-DR3: what its reads of them get, and where the
    /// breakpoints its DR7 enables are while it runs. Any value is sound to
    /// load: it is matched against the guest's own accesses alone, and only
    /// while the DR7 `vmrun` loads for the guest enables it.
    pub fn debug_addrs(&self) -> &[u64; 4] {
        &self.debug_addrs
    }

    pub fn debug_addrs_mut(&mut self) -> &mut [u64; 4] {
        &mut self.debug_addrs
    }

    /// The save area and the registers together, for a caller that has to
    /// touch both (CPUID fills RAX and RBX/RCX/RDX): two disjoint fields, so
    /// the borrow checker is content where two calls would not be.
    pub fn save_and_regs_mut(&mut self) -> (&mut vmcb::Save, &mut GuestRegs) {
        (&mut self.vmcb.get_mut().save, &mut self.regs)
    }

    /// Enter the guest on the CPU this runs on, and come back when it
    /// exits: the exit is in the VMCB's control area. Returns the CPU it ran
    /// on, or [`NotRun`] with the CPU it would have and why not -- checked
    /// with interrupts off, so that what was checked is still so when
    /// `vmrun` runs.
    ///
    /// Before it enters, the VMCB is made safe for the host whatever the
    /// caller put in it: the intercepts in `HOST_CR`, `HOST_DR`,
    /// `HOST_MISC1`, `HOST_MISC2` and `HOST_EXCEPTIONS` set, CR4.MCE set in
    /// the guest's CR4, physical interrupts masked by the host's flag
    /// and not the guest's, nested paging on over `nested` and SEV, AVIC
    /// and virtual VMSAVE off, the permission maps `perms`, and nothing
    /// assumed clean; and the CPU's DR0-DR3 are made the guest's
    /// ([`LoadedDebugAddrs`]). The ASID and the TLB control are this CPU's to give
    /// ([`Asids`]): the one the guest had while it keeps to this CPU, this
    /// generation and this table, the next one otherwise, and a flush of
    /// everything when a generation ends.
    ///
    /// # Safety
    /// `nested.root` is the top of a nested page table that maps nothing but
    /// memory given to this guest, and the table and that memory stay
    /// allocated until this returns. `nested.id` is that table's alone, and
    /// the table keeps it only while every translation it has made is still
    /// what it would make: it gains entries, never loses or narrows one. The
    /// guest's translations from earlier entries stay in the TLB for exactly
    /// as long as the id does.
    ///
    /// `host_areas[cpu]`, for the CPU this runs on, is 0 or the physical
    /// address of the host save area that CPU was given when SVM was turned
    /// on there, a page that stays allocated until this returns: `vmrun`
    /// writes the host's state into whatever `VM_HSAVE_PA` names, and
    /// `#vmexit` reads it back from there.
    ///
    /// With `kick`, the entry is the vCPU's in [`Kick`]'s sense: refused
    /// ([`NotRun::Kicked`]) when a kick came after its `prepare`, and marked
    /// outside the guest again once it is back.
    pub unsafe fn run(
        &mut self,
        perms: &Permissions,
        nested: Nested,
        host_areas: &[AtomicU64],
        kick: Option<&Kick>,
        mut fast: Option<&mut dyn super::fast::FastExit>,
    ) -> core::result::Result<u32, NotRun> {
        {
            let v = self.vmcb.get_mut();
            v.save.cr4 |= CR4_MCE;
            let c = &mut v.control;
            c.intercept_cr |= HOST_CR;
            c.intercept_dr |= HOST_DR;
            c.intercept_misc1 |= HOST_MISC1;
            c.intercept_misc2 |= HOST_MISC2;
            c.intercept_exceptions |= HOST_EXCEPTIONS;
            c.int_ctl = (c.int_ctl | vmcb::int_ctl::V_INTR_MASKING)
                & !(vmcb::int_ctl::AVIC_ENABLE | vmcb::int_ctl::X2AVIC_ENABLE);
            c.nested_ctl = vmcb::nested::NP_ENABLE;
            c.nested_cr3 = nested.root;
            c.iopm_base_pa = perms.iopm.phys();
            c.msrpm_base_pa = perms.msrpm.phys();
            c.virt_ext = 0;
            c.clean = 0;
        }

        let guest = self.vmcb.phys();
        let host = self.host.phys();
        let regs: *mut GuestRegs = &mut self.regs;
        let fp = &mut self.fp;
        let msrs = &mut self.msrs;
        let debug_addrs = self.debug_addrs;
        let flush_always = self.flush_always;
        let tag = &mut self.asid;
        let vmcb = &mut self.vmcb;
        let profile = &mut self.profile;
        let last_run = &mut self.last_run;
        let answered = &mut self.answered;
        let stamp = |on: bool| if on { cpu::rdtsc() } else { 0 };
        /* `with` is None only on a CPU past the table, which no CPU the
         * extension is on for is. */
        let off = || NotRun::Off { cpu: kcore::cpu::id() };
        super::ENTRIES.with(|entries, cpu| {
            let cpu = cpu as u32;
            let timed = timed(profile.is_some());
            let t0 = stamp(timed);
            let expected = host_areas.get(cpu as usize).map_or(0, |a| a.load(Ordering::Acquire));
            /* SVM on, and the host save area the one this CPU was given --
             * not one some earlier load left behind -- and with interrupts
             * off, still so until the stub returns: turning SVM off is an
             * IPI, which waits. */
            if expected == 0 || !enabled() || host_area() != expected {
                return Err(NotRun::Off { cpu });
            }
            let cr4 = cpu::read_cr4();
            if cr4 & CR4_LA57 != 0 {
                return Err(NotRun::FiveLevelPaging { cpu });
            }
            let Some(fp_entry) = fp.entry(cpu) else {
                return Err(NotRun::Xstate { cpu, xcr0: fp.xcr0() });
            };
            /* With interrupts off: a kick from here on is an interrupt held
             * pending on this CPU, which ends the guest's turn as soon as it
             * begins; one before this is refused here. */
            if let Some(k) = kick {
                if !k.entering(cpu) {
                    return Err(NotRun::Kicked { cpu });
                }
            }
            /* Here, with interrupts off, so that the CPU the ASID is for is
             * the CPU `vmrun` runs on. Never 0, the host's: `vmrun` refuses
             * that itself, and the refusal hands the guest nothing. */
            let Some((asid, mut control)) = entries.asids.assign(tag, cpu, nested.id) else {
                /* Past `entering`: not in the guest after all, as each of
                 * VT-x's late refusals says -- or a notification sent now
                 * would be taken for delivered. */
                if let Some(k) = kick {
                    k.left();
                }
                return Err(NotRun::Off { cpu });
            };
            if flush_always {
                control = vmcb::tlb::FLUSH_ALL;
            }
            {
                let c = &mut vmcb.get_mut().control;
                c.guest_asid = asid;
                c.tlb_control = control;
            }
            /* The x87, SSE and AVX registers and XCR0 are the guest's from
             * here to the save after the exit -- loaded only when the CPU's
             * registers are not this guest's already from its last exit
             * here, which the host, using none of them, leaves as they were.
             * CR4.OSFXSR and OSXSAVE, which the loads and saves need, were
             * set for this CPU when SVM was turned on for it (`super::fp`),
             * and stay until it is turned off: setting them around each
             * entry cost two serializing writes of CR4 an exit. `entry`
             * held above, with interrupts off since. */
            let t1 = stamp(timed);
            unsafe { fp.load(cpu, fp_entry) };
            /* TSC_AUX the guest's likewise, for its RDTSCP and RDPID: put
             * there where the CPU holds another's, and left after the exit,
             * which no read of the host's needs. */
            unsafe { msrs.load(cpu) };
            /* The breakpoint addresses are the guest's from here on, armed
             * by its own DR7 once `vmrun` loads it. The host's DR7 enables
             * none: nothing in this kernel writes it, and the `#vmexit` of
             * any earlier entry here left it with all four off. */
            unsafe { entries.debug_addrs.load(&debug_addrs) };
            /* Another guest CPU than the last on this CPU, or this one
             * after an IBPB it asked for: the predictors trained before are
             * not to steer it (`super::spec`). */
            if entries.spec.entering(msrs.id(), msrs.ibpbs()) {
                msrs.barrier();
            }
            let speculation = entries.spec.svm_entry();
            let flags = if speculation.ibpb_exit() { RUN_IBPB } else { 0 };
            /* Entered again at once after each exit `fast` answers
             * (`super::fast`), all of it with interrupts off and the guest's
             * registers the CPU's; a kick that came meanwhile ends it as a
             * kick's refusal of an entry would, the write answered. */
            let mut kicked = false;
            let (t2, t3) = loop {
                /* Its IA32_SPEC_CTRL over the host's: through the VMCB on a
                 * CPU with virtual SPEC_CTRL, whose `vmrun` loads it from
                 * there and whose exit puts the host's back; in the MSR
                 * otherwise, put back after the exit (`super::spec`). */
                let spec_ctrl = match entries.spec.vmcb_spec_ctrl(msrs.spec_ctrl()) {
                    Some(value) => {
                        vmcb.get_mut().save.spec_ctrl = value;
                        Some(value)
                    }
                    None => {
                        let meant = entries.spec.load_guest(msrs.spec_ctrl());
                        if msrs.measuring() { entries.spec.read_spec_ctrl() } else { meant }
                    }
                };
                msrs.ran(spec_ctrl);

                /* The two VMCBs are pages this guest owns, `regs` is its own
                 * field, the checks above are the rest of what the stub
                 * needs, and RUN_IBPB is given only where `super::spec` found
                 * IBPB. */
                let t2 = stamp(timed);
                unsafe { vmrun_stub(guest, regs, host, flags) };
                let t3 = stamp(timed);
                if flags & RUN_IBPB != 0 {
                    speculation.count_exit_barrier(cpu);
                }
                entries.spec.exited(false);
                let exit_code = vmcb.get().control.exit_code;
                entries.asids.entered(vmcb.get().control.tlb_control, exit_code);

                /* A WRMSR, the CPU's next RIP for it, no single-step's #DB
                 * owed after it, and no event whose delivery the exit cut
                 * short -- which an instruction's intercept never is. */
                let Some(f) = fast.as_deref_mut() else { break (t2, t3) };
                let (rip, next_rip, rflags, rax, cut_short) = {
                    let v = vmcb.get();
                    (v.save.rip, v.control.next_rip, v.save.rflags, v.save.rax,
                     v.control.exit_int_info & vmcb::event::VALID != 0)
                };
                if exit_code != vmcb::exit::MSR || vmcb.get().control.exit_info1 != 1 || rflags & RFLAGS_TF != 0
                    || next_rip <= rip || cut_short
                {
                    break (t2, t3);
                }
                let mut ran = *last_run;
                ran.next(timed, t2, t3);
                /* `regs` is this guest's own field, written by the stub. */
                let (rcx, rdx) = unsafe { ((*regs).rcx, (*regs).rdx) };
                let value = ((rdx & 0xFFFF_FFFF) << 32) | (rax & 0xFFFF_FFFF);
                if !f.wrmsr(rcx as u32, value, rip, ran) {
                    break (t2, t3);
                }
                *last_run = ran;
                *answered += 1;
                /* Past it, out of a STI's shadow it was in, nothing of the
                 * TLB to flush again -- the ASID is as it was -- and nothing
                 * to inject: an event given at the entry was delivered,
                 * which the CPU's #VMEXIT says by clearing the field, and
                 * `hv` by clearing it after every exit (`requeue_event`). */
                {
                    let v = vmcb.get_mut();
                    v.save.rip = next_rip;
                    v.control.int_state &= !vmcb::int_state::SHADOW;
                    v.control.tlb_control = vmcb::tlb::NOTHING;
                    v.control.event_inj = 0;
                }
                if let Some(k) = kick {
                    if !k.entering(cpu) {
                        kicked = true;
                        break (t2, t3);
                    }
                }
            };
            if !kicked {
                last_run.next(timed, t2, t3);
                if let Some(k) = kick {
                    k.left();
                }
            }

            /* Interrupts still off since the load, and XCR0 the guest's:
             * its XSETBV exits (`HOST_MISC2`). */
            unsafe { fp.save(cpu) };
            if let Some(p) = profile.as_mut() {
                let t4 = stamp(timed);
                p.entries += 1;
                p.checks += t1.saturating_sub(t0);
                p.switch_in += t2.saturating_sub(t1);
                p.world += t3.saturating_sub(t2);
                p.switch_out += t4.saturating_sub(t3);
            }

            let exit_code = vmcb.get().control.exit_code;
            if kicked {
                /* An exit answered, the next entry refused by a kick: no exit
                 * for the run loop, the guest past the write in its VMCB. */
                return Err(NotRun::Kicked { cpu });
            }

            /* Still on this CPU, with interrupts off: an intercepted machine
             * check is one the host's handler has not seen, and the CPU will
             * not deliver it. Raising the vector hands it over as though it
             * had been -- to a handler that panics, which is what a machine
             * check in this kernel is. */
            if exit_code == vmcb::exit::EXCP_BASE + VECTOR_MC as u64 {
                /* Vector 18's gate, as the CPU would have used it; the
                 * handler takes no error code, and `int` pushes none. */
                unsafe { asm!("int 0x12") };
            }
            Ok(cpu)
        })
        .unwrap_or_else(|| Err(off()))
    }
}

/// [`vmrun_stub`]'s flags: an IBPB right after the exit.
const RUN_IBPB: u64 = 1 << 0;

/// RFLAGS.TF: a guest single-stepping, whose #DB after an instruction the
/// fast path leaves to the run loop.
const RFLAGS_TF: u64 = 1 << 8;

/// Enter the guest whose VMCB is at `guest_vmcb` with the registers in
/// `regs`, and come back at its next `#vmexit` with the registers stored
/// back into `regs`.
///
/// Around `vmrun`, with GIF clear so that nothing at all -- no interrupt, no
/// NMI -- runs until the host's state is back whole:
///
/// - `vmsave` into `host_vmcb`, `vmload` from the guest's: `vmrun` switches
///   neither FS, GS, TR and LDTR nor the syscall MSRs, and this kernel keeps
///   its per-CPU data at the GS base. A guest's GS left in place after an
///   exit is the next interrupt handler reading another CPU's data.
/// - `sti` just before `vmrun`: with the VMCB's interrupt masking on, it is
///   the host's IF that `vmrun` saves which decides whether a physical
///   interrupt ends the guest's turn -- it has to be set -- and with GIF
///   clear it lets nothing in here.
/// - `cli` just after, so that `stgi` at the end opens GIF with interrupts
///   still off; the interrupt that ended the guest's turn is taken when the
///   caller turns them back on.
/// - After the exit, with `flags` holding [`RUN_IBPB`], an IBPB as soon as
///   the guest's registers are stored: before the return stack's refill,
///   the host's first `ret` and any branch of the host's a guest could
///   have trained.
/// - Then the guest's values cleared out of every register the caller is
///   not given back, and the return stack refilled before the first `ret`
///   (`super::spec`).
///
/// The SysV callee-saved registers are the host's to keep and the guest
/// overwrites them all, so they go on the stack, which `#vmexit` gives back
/// with RSP. So does RAX, the VMCB address `vmrun` was given.
///
/// # Safety
/// SVM is on for this CPU, its host save area is live, interrupts are off,
/// both VMCBs are pages that stay allocated, `regs` is valid for reads and
/// writes, and [`RUN_IBPB`] is given only on a CPU with IBPB: what
/// [`Guest::run`] checks and owns, the last from `super::spec`.
#[unsafe(naked)]
unsafe extern "C" fn vmrun_stub(guest_vmcb: u64, regs: *mut GuestRegs, host_vmcb: u64, flags: u64) {
    naked_asm!(
        "push rbp",
        "push rbx",
        "push r12",
        "push r13",
        "push r14",
        "push r15",
        /* What is needed after the exit: the flags, the host VMCB, then
         * `regs`. */
        "push rcx",
        "push rdx",
        "push rsi",
        "clgi",
        "mov rax, rdx",
        "vmsave rax",
        "mov rax, rdi",
        "vmload rax",
        "mov rbx, [rsi + {rbx}]",
        "mov rcx, [rsi + {rcx}]",
        "mov rdx, [rsi + {rdx}]",
        "mov rdi, [rsi + {rdi}]",
        "mov rbp, [rsi + {rbp}]",
        "mov r8, [rsi + {r8}]",
        "mov r9, [rsi + {r9}]",
        "mov r10, [rsi + {r10}]",
        "mov r11, [rsi + {r11}]",
        "mov r12, [rsi + {r12}]",
        "mov r13, [rsi + {r13}]",
        "mov r14, [rsi + {r14}]",
        "mov r15, [rsi + {r15}]",
        "mov rsi, [rsi + {rsi}]",
        "sti",
        "vmrun rax",
        /* #vmexit: RAX and RSP are the host's again, every other register
         * the guest's, GIF clear. */
        "cli",
        "push rsi",
        "mov rsi, [rsp + 8]",
        "mov [rsi + {rbx}], rbx",
        "mov [rsi + {rcx}], rcx",
        "mov [rsi + {rdx}], rdx",
        "mov [rsi + {rdi}], rdi",
        "mov [rsi + {rbp}], rbp",
        "mov [rsi + {r8}], r8",
        "mov [rsi + {r9}], r9",
        "mov [rsi + {r10}], r10",
        "mov [rsi + {r11}], r11",
        "mov [rsi + {r12}], r12",
        "mov [rsi + {r13}], r13",
        "mov [rsi + {r14}], r14",
        "mov [rsi + {r15}], r15",
        "pop rdi",
        "mov [rsi + {rsi}], rdi",
        /* The IBPB, where the flags ask for it: what the guest trained is
         * gone before anything of the host's is predicted from it. Its
         * flag is a compare with memory, as VT-x's stub has them; RAX, the
         * guest VMCB's address `vmsave` wants below, is kept in RDI, which
         * is cleared after. */
        "test qword ptr [rsp + 16], {run_ibpb}",
        "jz 5f",
        "mov rdi, rax",
        "mov ecx, {msr_pred_cmd}",
        "mov eax, {pred_cmd_ibpb}",
        "xor edx, edx",
        "wrmsr",
        "mov rax, rdi",
        "5:",
        /* The guest's values out of every register the caller is not
         * given back by the pops below: none reaches host code running past
         * a branch it has not resolved (`super::spec`). RSI holds `regs`,
         * the host's own; RAX, the guest VMCB's address. */
        "xor ecx, ecx",
        "xor edx, edx",
        "xor edi, edi",
        "xor r8d, r8d",
        "xor r9d, r9d",
        "xor r10d, r10d",
        "xor r11d, r11d",
        /* The return stack refilled before the first `ret` can be predicted
         * from what the guest left in it: calls of the stub's own, each
         * over a trap that a return predicted to it lands on, the stack put
         * back after every two, and a fence for the loop's last branch --
         * KVM's FILL_RETURN_BUFFER. GIF is clear, so nothing runs between
         * the exit and this. */
        "mov ecx, {rsb_pairs}",
        "2:",
        "call 3f",
        "int3",
        "3:",
        "call 4f",
        "int3",
        "4:",
        "add rsp, 16",
        "dec ecx",
        "jnz 2b",
        "lfence",
        "vmsave rax",
        "mov rax, [rsp + 8]",
        "vmload rax",
        "stgi",
        "add rsp, 24",
        "pop r15",
        "pop r14",
        "pop r13",
        "pop r12",
        "pop rbx",
        "pop rbp",
        "ret",
        rsb_pairs = const super::spec::RSB_ENTRIES / 2,
        run_ibpb = const RUN_IBPB,
        msr_pred_cmd = const super::spec::MSR_PRED_CMD,
        pred_cmd_ibpb = const super::spec::PRED_CMD_IBPB,
        rbx = const offset_of!(GuestRegs, rbx),
        rcx = const offset_of!(GuestRegs, rcx),
        rdx = const offset_of!(GuestRegs, rdx),
        rsi = const offset_of!(GuestRegs, rsi),
        rdi = const offset_of!(GuestRegs, rdi),
        rbp = const offset_of!(GuestRegs, rbp),
        r8 = const offset_of!(GuestRegs, r8),
        r9 = const offset_of!(GuestRegs, r9),
        r10 = const offset_of!(GuestRegs, r10),
        r11 = const offset_of!(GuestRegs, r11),
        r12 = const offset_of!(GuestRegs, r12),
        r13 = const offset_of!(GuestRegs, r13),
        r14 = const offset_of!(GuestRegs, r14),
        r15 = const offset_of!(GuestRegs, r15),
    );
}
