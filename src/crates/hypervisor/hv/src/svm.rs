//! A guest's CPU under AMD-V: the VMCB as this hypervisor fills it in, the
//! exits it comes back with, and what to say when the CPU refuses one.
//!
//! Everything here is policy -- which instructions a guest is stopped at,
//! what state it starts in -- and none of it can hand the guest the host:
//! what keeps the host's CPU the host's, `hvarch::x86::svm::Guest::run` sets
//! on every entry whatever this module wrote.

use core::fmt::Write;
use core::sync::atomic::AtomicU64;

use hvarch::x86::fast::FastExit;
use hvarch::x86::svm::vmcb::{self, attrib, Segment};
use hvarch::x86::svm::{self as arch, Guest, GuestRegs, Kick, NotRun, Permissions};
use hvarch::{Caps, Result};

use crate::memory::GuestMemory;
use crate::vm::Refusal;

/* Control register and EFER bits a guest's starting state is made of. */
pub const CR0_PE: u64 = 1 << 0;
pub const CR0_MP: u64 = 1 << 1;
pub const CR0_ET: u64 = 1 << 4;
pub const CR0_NE: u64 = 1 << 5;
pub const CR0_WP: u64 = 1 << 16;
pub const CR0_NW: u64 = 1 << 29;
pub const CR0_CD: u64 = 1 << 30;
pub const CR0_PG: u64 = 1 << 31;
pub const CR4_PAE: u64 = 1 << 5;
pub const CR4_MCE: u64 = 1 << 6;
pub const CR4_PCIDE: u64 = 1 << 17;
pub const EFER_LME: u64 = 1 << 8;
pub const EFER_LMA: u64 = 1 << 10;
pub const EFER_SVME: u64 = 1 << 12;

/// Every bit EFER may have: SCE, LME, LMA, NXE, SVME, LMSLE, FFXSR, TCE.
const EFER_DEFINED: u64 = 0xFD01;
/// Every CR4 bit an AMD part may have set: VME through OSXMMEXCPT, UMIP,
/// LA57, FSGSBASE, PCIDE, OSXSAVE, SMEP, SMAP, PKE, CET. VMXE and SMXE are
/// Intel's and reserved here.
const CR4_DEFINED: u64 = 0x00F7_1FFF;

/// The PAT every x86 CPU comes out of reset with: WB, WT, UC-, UC, twice.
pub const PAT_RESET: u64 = 0x0007_0406_0007_0406;
const RFLAGS_RESERVED_ONE: u64 = 1 << 1;
const DR6_RESET: u64 = 0xFFFF_0FF0;
/// DR6.BS: the #DB was a single step's.
const DR6_BS: u64 = 1 << 14;
/// RFLAGS.TF: a single step after every instruction.
const RFLAGS_TF: u64 = 1 << 8;
const VECTOR_DB: u64 = 1;
const DR7_RESET: u64 = 0x400;
/// DR7's general-detect bit, which a CPU clears as it enters a #DB handler.
const DR7_GD: u64 = 1 << 13;
/// How many debug registers an exit code can name a `mov` of, each way.
const DEBUG_REGS: u64 = 16;
/// A real-mode segment's limit: 64 KiB.
const REAL_MODE_LIMIT: u32 = 0xFFFF;

/// Lengths of the instructions an intercept stops a guest at, for a CPU
/// without next-RIP save: each intercept is for exactly one instruction, so
/// its length is a constant and not a decoder's answer. A prefix the guest
/// put on one of them is the guest's own undoing, not the host's.
const LEN_HLT: u64 = 1;
const LEN_CPUID: u64 = 2;
const LEN_MSR: u64 = 2;
const LEN_VMMCALL: u64 = 3;
const LEN_WBINVD: u64 = 2;
const LEN_ICEBP: u64 = 1;
/// XSETBV is `0F 01 D1`.
const LEN_XSETBV: u64 = 3;
/// PAUSE is `F3 90`, REP NOP.
const LEN_PAUSE: u64 = 2;
/// With the pause filter, how many PAUSEs in a row a guest runs before its
/// PAUSE intercept is taken: a spin a few microseconds long, where every
/// PAUSE stopping it would cost a spinlock's waiter an exit for each look.
const PAUSE_FILTER_COUNT: u16 = 128;

pub use crate::exit::{Exit, Instr, Io};

/// The state INIT and a start-up IPI with `vector` leave a CPU in, into
/// `s`: real mode at `vector` * 4 KiB, as both backends start one. `efer` is
/// what EFER holds beside what the guest sets -- SVME, for AMD-V.
pub fn real_mode(s: &mut vmcb::Save, vector: u8, efer: u64) {
    let code = Segment {
        selector: u16::from(vector) << 8,
        attrib: attrib::P | attrib::S | attrib::CODE | attrib::WRITE_OR_READ | attrib::ACCESSED,
        limit: REAL_MODE_LIMIT,
        base: u64::from(vector) << 12,
    };
    let data = Segment {
        selector: 0,
        attrib: attrib::P | attrib::S | attrib::WRITE_OR_READ | attrib::ACCESSED,
        limit: REAL_MODE_LIMIT,
        base: 0,
    };
    s.cs = code;
    s.ds = data;
    s.es = data;
    s.ss = data;
    s.fs = data;
    s.gs = data;
    s.gdtr = Segment { limit: REAL_MODE_LIMIT, ..Segment::default() };
    s.idtr = Segment { limit: REAL_MODE_LIMIT, ..Segment::default() };
    s.ldtr = Segment { attrib: attrib::P | attrib::TYPE_LDT, limit: REAL_MODE_LIMIT, ..Segment::default() };
    /* A busy TSS of the 32-bit kind: what reset leaves, and the one type VT-x
     * takes for TR in every mode a guest can switch to without a new TR. */
    s.tr = Segment { attrib: attrib::P | attrib::TYPE_TSS64_BUSY, limit: REAL_MODE_LIMIT, ..Segment::default() };
    s.cpl = 0;
    s.efer = efer;
    s.cr0 = CR0_ET;
    s.cr2 = 0;
    s.cr3 = 0;
    s.cr4 = 0;
    s.dr6 = DR6_RESET;
    s.dr7 = DR7_RESET;
    s.rflags = RFLAGS_RESERVED_ONE;
    s.rip = 0;
    s.rsp = 0;
    s.rax = 0;
    s.star = 0;
    s.lstar = 0;
    s.cstar = 0;
    s.sfmask = 0;
    s.kernel_gs_base = 0;
    s.sysenter_cs = 0;
    s.sysenter_esp = 0;
    s.sysenter_eip = 0;
    s.g_pat = PAT_RESET;
}

/// What a PVH image starts from (`crate::pvh`): its 32-bit entry.
pub struct ProtectedMode {
    pub entry: u32,
}

/* The PVH entry's segment selectors, which the ABI leaves unspecified: a
 * boot GDT's usual code and data slots, should the image look. Its TSS is
 * the 32-bit kind, 0x68 bytes at 0. */
const PVH_CODE_SELECTOR: u16 = 0x10;
const PVH_DATA_SELECTOR: u16 = 0x18;
const PVH_TSS_LIMIT: u32 = 0x67;

/// The state the PVH entry is started in, into `s`: what reset leaves, as
/// [`real_mode`] puts it, but in 32-bit protected mode -- CS a flat 32-bit
/// execute/read segment and the others flat read/write data, base 0 and a
/// 4 GiB limit; a busy 32-bit TSS; CR0 with PE and ET alone, so paging off;
/// interrupts off; and `RIP` at `p.entry`. `efer` as for `real_mode`.
pub fn protected_mode(s: &mut vmcb::Save, p: &ProtectedMode, efer: u64) {
    real_mode(s, 0, efer);
    let flat = 0xFFFF_FFFF;
    let code = Segment {
        selector: PVH_CODE_SELECTOR,
        attrib: attrib::P | attrib::S | attrib::CODE | attrib::WRITE_OR_READ | attrib::ACCESSED | attrib::DB
            | attrib::G,
        limit: flat,
        base: 0,
    };
    let data = Segment {
        selector: PVH_DATA_SELECTOR,
        attrib: attrib::P | attrib::S | attrib::WRITE_OR_READ | attrib::ACCESSED | attrib::DB | attrib::G,
        limit: flat,
        base: 0,
    };
    s.cs = code;
    s.ds = data;
    s.es = data;
    s.ss = data;
    s.fs = data;
    s.gs = data;
    s.tr = Segment { attrib: attrib::P | attrib::TYPE_TSS64_BUSY, limit: PVH_TSS_LIMIT, ..Segment::default() };
    s.cr0 = CR0_PE | CR0_ET;
    s.rip = u64::from(p.entry);
}

/// The general-purpose registers out of reset: all 0 but EDX, which holds
/// the processor's signature -- family, model and stepping, CPUID leaf 1's
/// EAX -- as the guest's CPUID gives it.
pub fn reset_regs() -> GuestRegs {
    GuestRegs { rdx: u64::from(crate::policy::cpuid(1, 0, &crate::policy::Asker::RESET).eax), ..GuestRegs::default() }
}

/// Exceptions that push an error code, which an intercept of them leaves
/// in EXITINFO1.
const HAS_ERROR_CODE: u32 = (1 << 8) | (1 << 10) | (1 << 11) | (1 << 12) | (1 << 13)
    | (1 << 14) | (1 << 17) | (1 << 21) | (1 << 29) | (1 << 30);

/// One guest CPU.
pub struct Vcpu {
    guest: Guest,
    /// The port and MSR permission maps: every one intercepted but the
    /// guest's own base MSRs. The backend owns them, so the world switch and
    /// its intercepts are one thing.
    perms: Permissions,
    /// The CPU writes the next instruction's address into the VMCB itself.
    nrip: bool,
    /// The guest is in its NMI handler: one was injected, and the IRET that
    /// ends the handler has not yet run. AMD-V keeps no such bit of the
    /// guest's -- short of vNMI, which this does not use -- so this is it,
    /// and the IRET intercept is what ends it, as KVM's does.
    nmi_masked: bool,
    /// Where the guest's IRET was when it stopped there: the NMI mask ends
    /// once the guest is past it, at an exit where RIP is elsewhere -- the
    /// intercept comes before the instruction runs.
    iret_at: Option<u64>,
    /// The CR4 the guest believes it has: what it last wrote, or started
    /// with. The VMCB's -- the one it runs with -- is this with MCE, which
    /// `hvarch` keeps there; the guest's reads of CR4 are answered from this.
    cr4: u64,
}

/// What a long-mode guest starts from: its page table, a GDT whose entries
/// match the segments below, a TSS, and where to begin.
pub struct LongMode {
    pub entry: u64,
    pub stack: u64,
    pub cr3: u64,
    pub gdt: u64,
    pub gdt_limit: u16,
    /// The IDT is at 0 with this limit; 0 for none at all, where the first
    /// interrupt or exception the guest does not have intercepted is a
    /// triple fault.
    pub idt_limit: u16,
    pub code_selector: u16,
    pub data_selector: u16,
    pub tss_selector: u16,
    pub tss: u64,
}

impl Vcpu {
    pub fn fp_mut(&mut self) -> &mut hvarch::x86::fp::GuestFp { self.guest.fp_mut() }

    /// A CPU that stops at the instructions a guest of this hypervisor is
    /// never allowed to run unseen, and at `exceptions` -- one bit per
    /// vector, for a guest whose every fault is the host's business.
    pub fn new(caps: &Caps, exceptions: u32) -> Result<Self> {
        let nrip = match &caps.detail {
            hvarch::x86::Detail::Svm(svm) => svm.has(arch::NRIP_SAVE),
            _ => false,
        };
        let filter = match &caps.detail {
            hvarch::x86::Detail::Svm(svm) => svm.has(arch::PAUSE_FILTER),
            _ => false,
        };
        let mut guest = Guest::new()?;
        let c = &mut guest.vmcb_mut().control;
        use vmcb::intercept::{misc1, misc2};
        /* PAUSE: a guest waiting in a spin loop for a tick of its timer is
         * given it when it comes, not at the host's next interrupt, ten
         * milliseconds on -- a kernel that measures one timer against
         * another while it spins (Linux, its APIC timer against its PIT)
         * sees them in step only then. After a run of them, where the CPU
         * can filter; every one, where it cannot. */
        c.intercept_misc1 = misc1::CPUID | misc1::HLT | misc1::RDPMC | misc1::RSM
            | misc1::TASK_SWITCH | misc1::FERR_FREEZE | misc1::PAUSE;
        if filter {
            c.pause_filter_count = PAUSE_FILTER_COUNT;
        }
        /* RDTSCP where the guest is not offered it, for the #UD a CPU
         * without it gives (`hvarch::x86::offers`): where it is, it runs in
         * the guest, reading the guest's own TSC_AUX. */
        let rdtscp = if hvarch::x86::offers().rdtscp { 0 } else { misc2::RDTSCP };
        c.intercept_misc2 = misc2::VMMCALL | rdtscp | misc2::ICEBP | misc2::WBINVD
            | misc2::MONITOR | misc2::MWAIT | misc2::MWAIT_ARMED | misc2::XSETBV | misc2::RDPRU;
        c.intercept_exceptions = exceptions;
        /* CR4: its writes, which `hvarch` intercepts whatever this asks, and
         * its reads, which the guest's own CR4 answers (`crate::cr`). */
        c.intercept_cr = vmcb::intercept::cr::READ_CR4 | vmcb::intercept::cr::WRITE_CR4;
        /* No ASID: each entry is given one by the CPU it is on
         * (`Guest::run`). */
        Ok(Self { guest, perms: Permissions::new()?, nrip, nmi_masked: false, iret_at: None, cr4: 0 })
    }

    /// Enter the guest over `memory`'s nested table and come back at its
    /// next exit, decoded -- the whole of what an entry is: the VMCB checked
    /// before the CPU sees it, the world switch, the event an exit
    /// interrupted put back, and the exit read out. A VMCB a rule refuses is
    /// [`Refusal::Vmcb`], naming it. The crate's own: a table comes only from
    /// the memory that owns every page it maps, and only
    /// [`crate::vm::Cpu::enter`] calls this, with the memory the CPU was
    /// made for.
    pub(crate) fn enter(&mut self, memory: &GuestMemory, host_areas: &[AtomicU64], kick: Option<&Kick>,
                        fast: Option<&mut dyn FastExit>)
        -> core::result::Result<(Exit, u32), Refusal>
    {
        self.check().map_err(Refusal::Vmcb)?;
        /* The nested table is `memory`'s: it maps nothing but that guest's
         * own pages and only grows (`crate::memory`); `host_areas` never
         * names a freed page (`crate::machine`). */
        let cpu = match unsafe { self.guest.run(&self.perms, memory.nested(), host_areas, kick, fast) } {
            Ok(cpu) => cpu,
            Err(NotRun::Kicked { cpu }) => return Ok((Exit::Kicked, cpu)),
            Err(NotRun::Off { cpu }) => return Err(Refusal::NotOn(cpu)),
            Err(NotRun::FiveLevelPaging { cpu }) => return Err(Refusal::FiveLevelPaging(cpu)),
            Err(NotRun::Flush { cpu }) => return Err(Refusal::Flush(cpu)),
            Err(NotRun::Controls { cpu, field, missing }) => return Err(Refusal::Controls { cpu, field, missing }),
            Err(NotRun::Xstate { cpu, xcr0 }) => return Err(Refusal::Xstate { cpu, xcr0 }),
        };
        self.requeue_event();
        /* The NMI handler's IRET, stopped at on the way in, has run once the
         * guest is anywhere else: NMIs are the guest's to take again. */
        if let Some(at) = self.iret_at {
            if self.save().rip != at {
                self.iret_at = None;
                self.nmi_masked = false;
            }
        }
        if self.control().exit_code == vmcb::exit::IRET {
            /* The end of the NMI handler, about to run: stopped at once, the
             * intercept off, and the mask kept until the guest is past it. */
            self.iret_at = Some(self.save().rip);
            self.guest.vmcb_mut().control.intercept_misc1 &= !vmcb::intercept::misc1::IRET;
            return Ok((Exit::NmiWindow, cpu));
        }
        Ok((self.exit(), cpu))
    }

    pub fn save(&self) -> &vmcb::Save {
        &self.guest.vmcb().save
    }

    pub fn save_mut(&mut self) -> &mut vmcb::Save {
        &mut self.guest.vmcb_mut().save
    }

    pub fn control(&self) -> &vmcb::Control {
        &self.guest.vmcb().control
    }

    pub fn regs(&self) -> &GuestRegs {
        self.guest.regs()
    }

    pub fn regs_mut(&mut self) -> &mut GuestRegs {
        self.guest.regs_mut()
    }

    pub fn save_and_regs_mut(&mut self) -> (&mut vmcb::Save, &mut GuestRegs) {
        self.guest.save_and_regs_mut()
    }

    /// The ASID of the last entry, for a report.
    pub fn asid(&self) -> Option<u32> {
        self.guest.asid()
    }

    /// Flush the whole TLB on every entry, as every entry did before there
    /// were ASIDs: for a benchmark to compare with.
    pub fn set_flush_always(&mut self, on: bool) {
        self.guest.set_flush_always(on);
    }

    /// Enter under a fresh ASID, dropping what the old one translated.
    pub fn flush_tlb(&mut self) {
        self.guest.forget_asid();
    }

    /// Time every entry from now on, or stop (`hvarch::x86::svm::Profile`).
    pub fn set_profile(&mut self, on: bool) {
        self.guest.set_profile(on);
    }

    pub fn profile(&self) -> Option<arch::Profile> {
        self.guest.profile()
    }

    /// Its last entry's world switch, where it was timed (`arch::Run`).
    pub fn last_run(&self) -> arch::Run {
        self.guest.last_run()
    }

    /// The host's interrupt its last exit was for: never known here -- an
    /// INTR exit takes the interrupt after `stgi`, saying nothing of it.
    pub fn host_vector(&self) -> Option<u8> {
        None
    }

    pub fn next_rip_saved(&self) -> bool {
        self.nrip
    }

    /// Long mode at CPL 0 with paging on: the state a 64-bit kernel is
    /// handed by a boot loader that has done the work of getting there.
    pub fn long_mode(&mut self, l: &LongMode) {
        let flat = 0xFFFF_FFFF;
        let code = Segment {
            selector: l.code_selector,
            attrib: attrib::P | attrib::S | attrib::CODE | attrib::WRITE_OR_READ | attrib::ACCESSED
                | attrib::L | attrib::G,
            limit: flat,
            base: 0,
        };
        let data = Segment {
            selector: l.data_selector,
            attrib: attrib::P | attrib::S | attrib::WRITE_OR_READ | attrib::ACCESSED | attrib::DB | attrib::G,
            limit: flat,
            base: 0,
        };
        /* MCE, as every kernel sets it -- and the VMCB's has it whatever the
         * guest does with it later (`hvarch`). */
        self.cr4 = CR4_PAE | CR4_MCE;
        /* No breakpoint address, as out of reset; DR6 and DR7 below. */
        *self.guest.debug_addrs_mut() = [0; 4];
        let s = self.save_mut();
        s.cs = code;
        s.ds = data;
        s.es = data;
        s.ss = data;
        s.fs = data;
        s.gs = data;
        s.gdtr = Segment { limit: l.gdt_limit as u32, base: l.gdt, ..Segment::default() };
        s.idtr = Segment { limit: l.idt_limit as u32, ..Segment::default() };
        s.ldtr = Segment { attrib: attrib::P | attrib::TYPE_LDT, limit: 0xFFFF, ..Segment::default() };
        s.tr = Segment {
            selector: l.tss_selector,
            attrib: attrib::P | attrib::TYPE_TSS64_BUSY,
            limit: 0x67,
            base: l.tss,
        };
        s.cpl = 0;
        s.efer = EFER_SVME | EFER_LME | EFER_LMA;
        s.cr0 = CR0_PE | CR0_MP | CR0_ET | CR0_NE | CR0_WP | CR0_PG;
        s.cr3 = l.cr3;
        s.cr4 = CR4_PAE | CR4_MCE;
        s.dr6 = DR6_RESET;
        s.dr7 = DR7_RESET;
        s.rflags = RFLAGS_RESERVED_ONE;
        s.rip = l.entry;
        s.rsp = l.stack;
        s.rax = 0;
        s.g_pat = PAT_RESET;
    }

    /// The PVH entry's state ([`protected_mode`]): the CR4 the guest
    /// believes it has 0, as the ABI asks -- the VMCB's keeps MCE.
    pub fn protected_mode(&mut self, p: &ProtectedMode) {
        protected_mode(self.save_mut(), p, EFER_SVME);
        self.cr4 = 0;
        self.save_mut().cr4 = CR4_MCE;
        *self.guest.debug_addrs_mut() = [0; 4];
    }

    /// Where INIT and then a start-up IPI with `vector` leave a CPU: real
    /// mode at `vector` * 4 KiB, CS's selector `vector` * 256 and base the
    /// page, every other segment and table at 0 with a 64 KiB limit, caching
    /// on (firmware turned it on before the OS was loaded, and INIT leaves
    /// it as it was), and nothing pending -- and under a fresh ASID, since
    /// what it translated before its reset is nothing it may use now.
    pub fn start_at_sipi(&mut self, vector: u8) {
        real_mode(self.save_mut(), vector, EFER_SVME);
        /* CR4 0, as reset leaves it -- the guest's; the VMCB's keeps MCE. */
        self.cr4 = 0;
        self.save_mut().cr4 = CR4_MCE;
        /* And DR0-DR3 0, as INIT leaves them; DR6 and DR7 are the VMCB's,
         * and `real_mode` set them. */
        *self.guest.debug_addrs_mut() = [0; 4];
        *self.regs_mut() = reset_regs();
        self.init_reset();
        self.guest.forget_asid();
    }

    /// The CR4 the guest believes it has, which its reads of CR4 get.
    pub fn cr4(&self) -> u64 {
        self.cr4
    }

    /// Its registers and what is on its way into it, for a VM's state
    /// (`vmstate`): the save area's and the stub's (`crate::state`), CR4 as
    /// it believes it, CR8, DR0-DR3, its x87, SSE and AVX registers, its own
    /// MSRs, the event queued for its next entry, its interrupt shadow and
    /// its NMI blocking. Read after an exit, with the guest out of the CPU.
    pub fn save_regs(&self) -> vmstate::Result<vmstate::Regs> {
        let mut r = vmstate::Regs::zeroed();
        crate::state::save_common(self.save(), self.regs(), &mut r);
        r.cr4 = self.cr4;
        r.cr8 = self.cr8();
        r.dr = *self.guest.debug_addrs();
        let m = self.guest.msrs();
        r.tsc_aux = m.tsc_aux();
        r.spec_ctrl = m.spec_ctrl();
        r.xcr0 = self.guest.xcr0();
        (r.xfd, r.xfd_err) = self.guest.fp().xfd();
        let (area, pkru) = self.guest.fp_area();
        r.xsave.try_reserve_exact(area.len()).map_err(|_| vmstate::Error("no memory for a CPU's registers"))?;
        r.xsave.extend_from_slice(area);
        self.guest.fp().scrub_export(&mut r.xsave);
        r.pkru = pkru;
        let c = self.control();
        r.event = crate::state::event_of(c.event_inj as u32, (c.event_inj >> 32) as u32);
        r.shadow = c.int_state & vmcb::int_state::SHADOW != 0;
        r.nmi_blocked = self.nmi_masked;
        Ok(r)
    }

    /// Made what `r` says -- a guest CPU restored -- under a fresh ASID, with
    /// no window asked for: every register checked first (`crate::state`),
    /// the XSAVE area by what this CPU's XRSTOR takes, its own MSRs by what
    /// the CPU's hold, and the VMCB then by the rules `vmrun` checks
    /// (`check`). Refused whole otherwise -- on a CPU made for it, which is
    /// dropped then.
    pub fn restore_regs(&mut self, r: &vmstate::Regs) -> vmstate::Result<()> {
        if r.pending_debug != 0 {
            return Err(vmstate::Error("debug exceptions pending, which AMD-V never leaves a CPU with"));
        }
        crate::state::check(r)?;
        if !self.guest.import_fp(&r.xsave, r.xcr0, r.pkru, r.xfd, r.xfd_err) {
            return Err(vmstate::Error("invalid or incompatible extended register state"));
        }
        if !self.guest.msrs_mut().set(r.tsc_aux, r.spec_ctrl, false) {
            return Err(vmstate::Error("a TSC_AUX or SPEC_CTRL this CPU's MSRs would refuse"));
        }
        {
            let (s, g) = self.guest.save_and_regs_mut();
            crate::state::restore_common(r, s, g)?;
            s.efer |= EFER_SVME;
            s.cr4 = r.cr4 | CR4_MCE;
        }
        self.cr4 = r.cr4;
        self.set_cr8(r.cr8);
        *self.guest.debug_addrs_mut() = r.dr;
        {
            use vmcb::{event, int_ctl, intercept};
            let c = &mut self.guest.vmcb_mut().control;
            c.event_inj = match &r.event {
                Some(e) => {
                    let (bits, error) = crate::state::event_bits(e);
                    u64::from(bits) | (u64::from(error.unwrap_or(0)) << event::ERROR_SHIFT)
                }
                None => 0,
            };
            c.int_state = if r.shadow { vmcb::int_state::SHADOW } else { 0 };
            c.int_ctl &= !int_ctl::V_IRQ;
            c.intercept_misc1 &= !intercept::misc1::VINTR;
            /* In its NMI handler: the IRET that ends it is stopped at to be
             * seen, as after an NMI injected here. */
            if r.nmi_blocked {
                c.intercept_misc1 |= intercept::misc1::IRET;
            } else {
                c.intercept_misc1 &= !intercept::misc1::IRET;
            }
        }
        self.nmi_masked = r.nmi_blocked;
        self.iret_at = None;
        self.guest.forget_asid();
        self.check().map_err(vmstate::Error)
    }

    /// The guest's TSC from its next entry on: the host's plus `offset`.
    pub fn set_tsc_offset(&mut self, offset: u64) {
        self.guest.vmcb_mut().control.tsc_offset = offset;
    }

    pub fn tsc_offset(&self) -> u64 {
        self.control().tsc_offset
    }

    /// Whether the guest is in 64-bit code: long mode active, and CS's L
    /// bit -- the VMCB's, as of the exit.
    pub fn in_64bit_code(&self) -> bool {
        let s = self.save();
        s.efer & EFER_LMA != 0 && s.cs.attrib & attrib::L != 0
    }

    /// The guest's DR0-DR3, which its reads of them get (`crate::dr`).
    pub fn debug_addrs(&self) -> [u64; 4] {
        *self.guest.debug_addrs()
    }

    /// Make `addrs` the guest's DR0-DR3, for a write of one performed for
    /// the guest (`crate::dr`): what its reads get from now on, and the
    /// CPU's from its next entry.
    pub fn set_debug_addrs(&mut self, addrs: [u64; 4]) {
        *self.guest.debug_addrs_mut() = addrs;
    }

    /// Make `value` the guest's CR4, from a write of it performed for the
    /// guest (`crate::cr`): what its reads get from now on, and with MCE the
    /// CR4 it runs with; with `flush`, its TLB flushed -- the next entry is
    /// under a fresh ASID -- as the CPU flushes it for the bits that changed.
    pub fn set_cr4(&mut self, value: u64, flush: bool) {
        self.cr4 = value;
        self.save_mut().cr4 = value | CR4_MCE;
        if flush {
            self.guest.forget_asid();
        }
    }

    /// What INIT clears beside the registers: an event waiting to be
    /// injected, the interrupt shadow, a request for an interrupt window,
    /// and the task priority, `V_TPR`.
    pub fn init_reset(&mut self) {
        use vmcb::{int_ctl, intercept};
        let c = &mut self.guest.vmcb_mut().control;
        c.event_inj = 0;
        c.int_state = 0;
        c.intercept_misc1 &= !(intercept::misc1::VINTR | intercept::misc1::IRET);
        c.int_ctl &= !(int_ctl::V_IRQ | int_ctl::V_TPR_MASK);
        self.nmi_masked = false;
        self.iret_at = None;
    }

    /// Whether the guest can take an NMI now: not in its NMI handler, not in
    /// an interrupt shadow, and no event already queued.
    pub fn nmi_allowed(&self) -> bool {
        let c = self.control();
        !self.nmi_masked && c.int_state & vmcb::int_state::SHADOW == 0 && c.event_inj & vmcb::event::VALID == 0
    }

    /// Inject an NMI on the next entry, and hold the next off until the
    /// handler's IRET has run -- which is intercepted to be seen.
    pub fn inject_nmi(&mut self) {
        use vmcb::{event, intercept};
        const VECTOR_NMI: u64 = 2;
        let c = &mut self.guest.vmcb_mut().control;
        c.event_inj = event::VALID | event::TYPE_NMI | VECTOR_NMI;
        c.intercept_misc1 |= intercept::misc1::IRET;
        self.nmi_masked = true;
        self.iret_at = None;
    }

    /// The guest's CR8, which `V_TPR` is: written by the guest's `mov` to
    /// CR8 with no exit, under `V_INTR_MASKING`.
    pub fn cr8(&self) -> u8 {
        (self.control().int_ctl & vmcb::int_ctl::V_TPR_MASK) as u8 & 0xF
    }

    pub fn set_cr8(&mut self, value: u8) {
        use vmcb::int_ctl;
        let c = &mut self.guest.vmcb_mut().control;
        c.int_ctl = (c.int_ctl & !int_ctl::V_TPR_MASK) | u32::from(value & 0xF);
    }

    /// Why the guest stopped, from what `#vmexit` wrote.
    pub fn exit(&self) -> Exit {
        let c = self.control();
        match c.exit_code {
            vmcb::exit::INTR | vmcb::exit::NMI | vmcb::exit::SMI | vmcb::exit::INIT => Exit::Host,
            vmcb::exit::CR4_READ => Exit::Cr4 { write: false, gpr: None },
            vmcb::exit::CR4_WRITE => Exit::Cr4 { write: true, gpr: None },
            vmcb::exit::CR8_WRITE => Exit::Cr8 { write: true, gpr: None },
            code if (vmcb::exit::DR_READ..vmcb::exit::DR_READ + DEBUG_REGS).contains(&code) => {
                Exit::Dr { write: false, dr: (code - vmcb::exit::DR_READ) as u8, gpr: None }
            }
            code if (vmcb::exit::DR_WRITE..vmcb::exit::DR_WRITE + DEBUG_REGS).contains(&code) => {
                Exit::Dr { write: true, dr: (code - vmcb::exit::DR_WRITE) as u8, gpr: None }
            }
            vmcb::exit::IOIO => {
                let info = c.exit_info1;
                use vmcb::ioio;
                let size = if info & ioio::SZ8 != 0 {
                    1
                } else if info & ioio::SZ16 != 0 {
                    2
                } else {
                    4
                };
                Exit::Io(Io {
                    port: (info >> ioio::PORT_SHIFT) as u16,
                    size,
                    input: info & ioio::IN != 0,
                    string: info & ioio::STRING != 0,
                    rep: info & ioio::REP != 0,
                    next_rip: c.exit_info2,
                })
            }
            vmcb::exit::HLT => Exit::Hlt,
            vmcb::exit::PAUSE => Exit::Pause,
            vmcb::exit::CPUID => Exit::Cpuid,
            vmcb::exit::MSR => Exit::Msr { write: c.exit_info1 & 1 != 0 },
            vmcb::exit::VMMCALL => Exit::Hypercall,
            /* SVM's own instructions, intercepted for the host: a guest
             * told it has no SVM is owed the #UD a CPU without it gives. */
            vmcb::exit::VMRUN | vmcb::exit::VMLOAD | vmcb::exit::VMSAVE | vmcb::exit::STGI
            | vmcb::exit::CLGI | vmcb::exit::SKINIT | vmcb::exit::INVLPGA => Exit::Undefined,
            /* Every other instruction an intercept here or in `hvarch`
             * asks for: by its name. RSM, which is any CPL's to run and a
             * #UD outside SMM, was once an exit no arm answered -- a user
             * process's `rsm` stopped its whole VM -- and INVD, a task switch
             * and FERR# freeze were, from the guest's kernel. */
            vmcb::exit::ICEBP => Exit::Instr(Instr::Icebp),
            vmcb::exit::RDPMC => Exit::Instr(Instr::Rdpmc),
            vmcb::exit::XSETBV => Exit::Instr(Instr::Xsetbv),
            vmcb::exit::WBINVD => Exit::Instr(Instr::Wbinvd),
            vmcb::exit::INVD => Exit::Instr(Instr::Invd),
            vmcb::exit::MONITOR => Exit::Instr(Instr::Monitor),
            vmcb::exit::MWAIT | vmcb::exit::MWAIT_ARMED => Exit::Instr(Instr::Mwait),
            vmcb::exit::RDTSCP => Exit::Instr(Instr::Rdtscp),
            vmcb::exit::RDPRU => Exit::Instr(Instr::Rdpru),
            vmcb::exit::RSM => Exit::Instr(Instr::Rsm),
            vmcb::exit::TASK_SWITCH => Exit::TaskSwitch,
            vmcb::exit::FERR_FREEZE => Exit::FerrFreeze,
            vmcb::exit::VINTR => Exit::IrqWindow,
            vmcb::exit::NPF => Exit::NestedFault { gpa: c.exit_info2, error: c.exit_info1 },
            vmcb::exit::SHUTDOWN => Exit::Shutdown,
            vmcb::exit::INVALID => Exit::Invalid,
            code if (vmcb::exit::EXCP_BASE..=vmcb::exit::EXCP_LAST).contains(&code) => {
                let vector = (code - vmcb::exit::EXCP_BASE) as u32;
                if vector == arch::VECTOR_MC {
                    Exit::MachineCheck
                } else {
                    Exit::Exception {
                        vector: vector as u8,
                        error: (HAS_ERROR_CODE & (1 << vector) != 0).then_some(c.exit_info1 as u32),
                    }
                }
            }
            code => Exit::Other { code, vmx: false },
        }
    }

    /// Give back to the guest an event the exit interrupted on its way in:
    /// an interrupt, an NMI or an exception whose delivery was cut short by
    /// the exit -- the host's interrupt arriving mid-delivery, a nested
    /// fault on the IDT or the stack -- is in `exit_int_info`, and lost
    /// unless the next entry injects it. The two fields have one format.
    ///
    /// Not a software interrupt, nor INT3 or INTO: the guest's RIP still
    /// points at the instruction that raised it, and running it again raises
    /// it again. (Retrying is what KVM did for years; it is wrong only for a
    /// code breakpoint on the instruction, which then fires twice.)
    ///
    /// Called after every exit. An exit that is itself an exception the
    /// host means to give the guest, with another event in `exit_int_info`,
    /// is the policy's to combine by the double-fault rules; nothing does
    /// that yet, and the built-in guests stop at any exception.
    pub fn requeue_event(&mut self) {
        use vmcb::event;
        let c = &mut self.guest.vmcb_mut().control;
        c.event_inj = 0;
        let info = c.exit_int_info;
        if info & event::VALID == 0 {
            return;
        }
        let kind = info & event::TYPE_MASK;
        let vector = info & event::VECTOR_MASK;
        let software = kind == event::TYPE_SOFT_INT
            || (kind == event::TYPE_EXCEPTION && (vector == 3 || vector == 4));
        if !software {
            c.event_inj = info;
        }
    }

    /// Step past the instruction the guest stopped at, `len` bytes long --
    /// or to wherever the CPU said it ends, when it says. Stepping past an
    /// instruction also steps out of the interrupt shadow it may have been
    /// in: the one instruction after STI has now run.
    pub fn skip(&mut self, len: u64) {
        self.step_over(len);
        self.stepped();
    }

    /// `skip` with no single step after it: for ICEBP, whose own #DB the
    /// run loop gives.
    fn step_over(&mut self, len: u64) {
        let nrip = self.nrip;
        let v = self.guest.vmcb_mut();
        v.save.rip = if nrip { v.control.next_rip } else { v.save.rip.wrapping_add(len) };
        v.control.int_state &= !vmcb::int_state::SHADOW;
    }

    /// After every instruction the host stepped past for the guest: with
    /// RFLAGS.TF set, the single step's #DB the instruction would have
    /// raised, DR6.BS set -- the CPU raises none for an instruction it never
    /// ran, and a debugger's `stepi` over a CPUID landed one instruction
    /// late, a uprobe's step after it ran the next. Not over an event
    /// already going in, which an instruction's intercept never cuts short.
    fn stepped(&mut self) {
        use vmcb::event;
        let v = self.guest.vmcb_mut();
        if v.save.rflags & RFLAGS_TF != 0 && v.control.event_inj & event::VALID == 0 {
            v.save.dr6 |= DR6_BS;
            v.control.event_inj = event::VALID | event::TYPE_EXCEPTION | VECTOR_DB;
        }
    }

    /// Step past an instruction the host performed for the guest, `len`
    /// bytes long by its own decoding -- never by the CPU's next RIP, which a
    /// nested fault does not give -- and out of the interrupt shadow it may
    /// have been in, as `skip` does.
    pub fn skip_emulated(&mut self, len: u64) {
        let v = self.guest.vmcb_mut();
        v.save.rip = v.save.rip.wrapping_add(len);
        v.control.int_state &= !vmcb::int_state::SHADOW;
        self.stepped();
    }

    /// Step past an I/O instruction: its end is always known.
    pub fn skip_io(&mut self, io: &Io) {
        let v = self.guest.vmcb_mut();
        v.save.rip = io.next_rip;
        v.control.int_state &= !vmcb::int_state::SHADOW;
        self.stepped();
    }

    pub fn skip_hlt(&mut self) {
        self.skip(LEN_HLT);
    }

    pub fn skip_cpuid(&mut self) {
        self.skip(LEN_CPUID);
    }

    pub fn skip_msr(&mut self) {
        self.skip(LEN_MSR);
    }

    pub fn skip_vmmcall(&mut self) {
        self.skip(LEN_VMMCALL);
    }

    pub fn skip_pause(&mut self) {
        self.skip(LEN_PAUSE);
    }

    /// Step past a WBINVD, which every x86 CPU has and a guest may run: the
    /// guest's caches are the host's, coherent, and with no device of its
    /// own doing DMA there is nothing its flush would be for. (WBNOINVD is the
    /// same instruction with an F3 prefix, a byte longer, and only next-RIP
    /// save tells them apart; the CPUID policy does not offer it.)
    pub fn skip_wbinvd(&mut self) {
        self.skip(LEN_WBINVD);
    }

    /// Step past an ICEBP (`int1`), intercepted: the #DB it raises, which
    /// the run loop gives the guest next, is a trap's, delivered after it.
    pub fn skip_icebp(&mut self) {
        self.step_over(LEN_ICEBP);
    }

    /// No split lock detection on an AMD part: every #AC is the guest's own.
    pub fn split_lock_ac(&self) -> bool {
        false
    }

    /// Never asked for: [`split_lock_ac`](Self::split_lock_ac) says no.
    pub fn step_split_lock(&mut self) {}

    /// Step past an XSETBV performed for the guest (`crate::cr::xsetbv`).
    pub fn skip_xsetbv(&mut self) {
        self.skip(LEN_XSETBV);
    }

    /// The guest's XCR0, which its entries make the CPU's.
    pub fn xcr0(&self) -> u64 {
        self.guest.xcr0()
    }

    /// Make `value` the guest's XCR0, for an XSETBV of it performed for the
    /// guest: false, and nothing changed, for one a CPU refuses.
    pub fn set_xcr0(&mut self, value: u64) -> bool {
        self.guest.set_xcr0(value)
    }

    /// How many entries put the guest's x87, SSE and AVX registers back into
    /// a CPU that held another's.
    pub fn fp_loads(&self) -> u64 {
        self.guest.fp_loads()
    }

    /// Its registers as the last exit saved them, in XSAVE's standard form.
    pub fn fp_area(&self) -> &[u8] {
        self.guest.fp_area().0
    }

    /// The guest's MSRs the extension does not switch: its TSC_AUX and
    /// IA32_SPEC_CTRL, and the IBPBs it asked for.
    pub fn msrs(&self) -> &hvarch::x86::msrs::GuestMsrs {
        self.guest.msrs()
    }

    pub fn msrs_mut(&mut self) -> &mut hvarch::x86::msrs::GuestMsrs {
        self.guest.msrs_mut()
    }

    /// Give the guest an exception of its own the host intercepted -- #DB,
    /// #AC, intercepted always for the delivery loops a guest could make of
    /// them -- as the CPU would have delivered it: the hardware exception,
    /// with its error code when it has one. A #DB's DR6 the CPU wrote into
    /// the VMCB as it took the exit, and it goes back in from there.
    pub fn reflect_exception(&mut self, vector: u8, error: Option<u32>) {
        use vmcb::event;
        /* A CPU entering its #DB handler clears DR7.GD; an event injected
         * through EVENTINJ does not, so it is done here, as VT-x's side
         * does: left set, the handler's own first access of a debug
         * register raised a #DB of its own. */
        if u64::from(vector) == VECTOR_DB {
            let dr7 = self.save().dr7;
            if dr7 & DR7_GD != 0 {
                self.save_mut().dr7 = dr7 & !DR7_GD;
            }
        }
        let code = error.map_or(0, |e| event::ERROR_VALID | (u64::from(e) << event::ERROR_SHIFT));
        self.guest.vmcb_mut().control.event_inj = event::VALID | event::TYPE_EXCEPTION | code | u64::from(vector);
    }

    /// Whether an event is queued for injection on the next entry -- one
    /// given back from `exit_int_info` by [`requeue_event`](Self::requeue_event),
    /// or one the policy injected. A vCPU with one has somewhere to go, halted
    /// or not.
    pub fn event_queued(&self) -> bool {
        self.guest.vmcb().control.event_inj & vmcb::event::VALID != 0
    }

    /// Whether the guest can take a maskable interrupt right now: its
    /// RFLAGS.IF is set, it is not in the shadow of a STI or MOV SS, and no
    /// event is already queued for injection.
    pub fn interruptible(&self) -> bool {
        let v = self.guest.vmcb();
        const IF: u64 = 1 << 9;
        v.save.rflags & IF != 0
            && v.control.int_state & vmcb::int_state::SHADOW == 0
            && v.control.event_inj & vmcb::event::VALID == 0
    }

    /// Inject an external interrupt of `vector` on the next entry: what the
    /// PIC hands the CPU when it takes an IRQ. Only when [`interruptible`]
    /// (`Self::interruptible`) says it may be taken.
    pub fn inject_extint(&mut self, vector: u8) {
        use vmcb::event;
        self.guest.vmcb_mut().control.event_inj =
            event::VALID | event::TYPE_INTR | vector as u64;
    }

    /// Ask the CPU to exit as soon as the guest could take an interrupt --
    /// its IF is set and it is out of any shadow -- so a pending IRQ that
    /// cannot be injected now is injected the moment it can. Uses SVM's
    /// virtual-interrupt mechanism: a virtual IRQ the guest never really
    /// takes (its vector is irrelevant, the VINTR intercept fires first),
    /// masked by the guest's own IF because `V_INTR_MASKING` is set.
    pub fn request_irq_window(&mut self) {
        use vmcb::{int_ctl, intercept};
        let c = &mut self.guest.vmcb_mut().control;
        c.intercept_misc1 |= intercept::misc1::VINTR;
        /* V_IRQ that the TPR does not mask (V_IGN_TPR), so the only thing
         * holding it is the guest's IF -- which is what we want to be told
         * about. V_TPR itself is the guest's CR8, and left as it is. */
        c.int_ctl |= int_ctl::V_IRQ | int_ctl::V_IGN_TPR;
    }

    /// Stop the guest at its next write of its task priority: an interrupt
    /// is requested that the TPR alone holds (`class` its class), and under
    /// V_INTR_MASKING a `mov` to CR8 is the guest's own, no exit -- the
    /// lowering was seen at the guest's next exit of another kind, a host
    /// tick on. KVM's way (`svm_update_cr8_intercept`): the CR8 write
    /// intercept, taken off with the window (`clear_irq_window`). Not a
    /// V_IRQ at that priority: whether it is taken at a V_TPR equal to it
    /// differs between QEMU's TCG, which takes it, and AMD's text -- a storm
    /// of VINTR exits on one, nothing on the other.
    pub fn request_tpr_window(&mut self, _class: u8) {
        self.guest.vmcb_mut().control.intercept_cr |= vmcb::intercept::cr::WRITE_CR8;
    }

    /// Take the interrupt-window request back once it is no longer needed.
    pub fn clear_irq_window(&mut self) {
        use vmcb::{int_ctl, intercept};
        let c = &mut self.guest.vmcb_mut().control;
        c.intercept_misc1 &= !intercept::misc1::VINTR;
        c.int_ctl &= !int_ctl::V_IRQ;
        c.intercept_cr &= !intercept::cr::WRITE_CR8;
    }

    /// Inject an invalid-opcode fault on the next entry: what a CPU raises for
    /// an instruction it does not have, and so the answer to one the guest
    /// was told by CPUID is not there -- MONITOR, MWAIT, RDTSCP, RDPRU --
    /// and runs anyway, or an XSETBV with CR4.OSXSAVE clear. The guest's RIP
    /// stays on the instruction.
    pub fn inject_ud(&mut self) {
        use vmcb::event;
        const VECTOR_UD: u64 = 6;
        self.guest.vmcb_mut().control.event_inj = event::VALID | event::TYPE_EXCEPTION | VECTOR_UD;
    }

    /// Inject a general-protection fault into the guest on the next entry:
    /// what a real CPU raises for a reserved MSR or an instruction the guest
    /// may not run. `#GP` pushes an error code, 0 here -- in protected mode;
    /// in real mode (an AP between its start-up IPI and PE) a CPU pushes
    /// none, and a handler there would take the word for its return
    /// address. The guest's RIP is left where it faulted, not stepped past
    /// -- the faulting instruction did not complete.
    pub fn inject_gp(&mut self) {
        use vmcb::event;
        const VECTOR_GP: u64 = 13;
        let code = if self.guest.vmcb().save.cr0 & CR0_PE != 0 { event::ERROR_VALID } else { 0 };
        self.guest.vmcb_mut().control.event_inj = event::VALID | event::TYPE_EXCEPTION | code | VECTOR_GP;
    }

    /// What `vmrun` would refuse this VMCB for, if anything -- the checks of
    /// the manual's "canonicalization and consistency checks" that a VMCB
    /// filled in here could fail, and a few of this hypervisor's own.
    ///
    /// The CPU's own answer is `VMEXIT_INVALID` and nothing more: no field,
    /// no rule. So every entry asks this first, and a VMCB it finds wrong
    /// is never handed to the CPU -- the refusal names the rule instead.
    pub fn check(&self) -> core::result::Result<(), &'static str> {
        let v = self.guest.vmcb();
        let s = &v.save;
        if s.efer & EFER_SVME == 0 {
            return Err("EFER.SVME is clear");
        }
        if s.efer & !EFER_DEFINED != 0 {
            return Err("EFER has a reserved bit set");
        }
        if s.cr0 >> 32 != 0 {
            return Err("CR0 has a bit set above 31");
        }
        if s.cr0 & CR0_NW != 0 && s.cr0 & CR0_CD == 0 {
            return Err("CR0.NW is set without CR0.CD");
        }
        if s.cr3 >> 52 != 0 {
            return Err("CR3 has a bit set above 51");
        }
        if s.cr4 & !CR4_DEFINED != 0 {
            return Err("CR4 has a reserved bit set");
        }
        if s.dr6 >> 32 != 0 || s.dr7 >> 32 != 0 {
            return Err("DR6 or DR7 has a bit set above 31");
        }
        let lme = s.efer & EFER_LME != 0;
        let pg = s.cr0 & CR0_PG != 0;
        if lme && pg && s.cr4 & CR4_PAE == 0 {
            return Err("EFER.LME and CR0.PG are set and CR4.PAE is not");
        }
        if lme && pg && s.cr0 & CR0_PE == 0 {
            return Err("EFER.LME and CR0.PG are set and CR0.PE is not");
        }
        if lme && pg && s.cr4 & CR4_PAE != 0 && s.cs.attrib & attrib::L != 0 && s.cs.attrib & attrib::DB != 0 {
            return Err("CS is 64-bit code with D set");
        }
        if (s.efer & EFER_LMA != 0) != (lme && pg) {
            return Err("EFER.LMA is not EFER.LME and CR0.PG");
        }
        for i in 0..8 {
            if !matches!((s.g_pat >> (i * 8)) & 0xFF, 0 | 1 | 4 | 5 | 6 | 7) {
                return Err("G_PAT has an entry that is not a memory type");
            }
        }
        if v.control.event_inj & vmcb::event::VALID != 0 {
            use vmcb::event;
            let kind = v.control.event_inj & event::TYPE_MASK;
            let vector = v.control.event_inj & event::VECTOR_MASK;
            if !matches!(kind, event::TYPE_INTR | event::TYPE_NMI | event::TYPE_EXCEPTION | event::TYPE_SOFT_INT) {
                return Err("the injected event is of a reserved type");
            }
            if kind == event::TYPE_EXCEPTION && (vector == 2 || vector > 31) {
                return Err("the injected exception is not an exception");
            }
        }
        Ok(())
    }

    /// The guest's state and the last exit, for a report: what to read
    /// first when a guest did not do what it was told.
    pub fn dump(&self, out: &mut dyn Write) -> core::fmt::Result {
        let v = self.guest.vmcb();
        let s = &v.save;
        let c = &v.control;
        let r = self.guest.regs();
        writeln!(out, "  rip {:#018x}  rsp {:#018x}  rflags {:#x}  cpl {}", s.rip, s.rsp, s.rflags, s.cpl)?;
        writeln!(out, "  rax {:#018x}  rbx {:#018x}  rcx {:#018x}  rdx {:#018x}", s.rax, r.rbx, r.rcx, r.rdx)?;
        writeln!(out, "  rsi {:#018x}  rdi {:#018x}  rbp {:#018x}", r.rsi, r.rdi, r.rbp)?;
        writeln!(out, "  cr0 {:#x}  cr2 {:#x}  cr3 {:#x}  cr4 {:#x}  efer {:#x}", s.cr0, s.cr2, s.cr3, s.cr4, s.efer)?;
        for (name, seg) in [("cs", &s.cs), ("ss", &s.ss), ("ds", &s.ds), ("tr", &s.tr)] {
            writeln!(out, "  {}  {:#06x} attrib {:#05x} limit {:#x} base {:#x}",
                     name, seg.selector, seg.attrib, seg.limit, seg.base)?;
        }
        writeln!(out, "  gdtr base {:#x} limit {:#x}  idtr base {:#x} limit {:#x}",
                 s.gdtr.base, s.gdtr.limit, s.idtr.base, s.idtr.limit)?;
        writeln!(out, "  exit {:#x}  info1 {:#x}  info2 {:#x}  intinfo {:#x}  int_state {:#x}",
                 c.exit_code, c.exit_info1, c.exit_info2, c.exit_int_info, c.int_state)?;
        Ok(())
    }
}
