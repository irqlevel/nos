//! The CPU, as the fuzzer has it: hvarch's types -- the VMCB's layout from
//! its own source -- and in place of AMD-V and VT-x a CPU whose guest is a
//! script (`vm::set_guest`). Entering it asks the script what the guest does
//! next: an exit, with whatever registers and memory the guest had set up
//! for it. What the run loop asks of the CPU in between -- an event
//! injected, a window requested -- is kept as the real backends keep it, and
//! the rules both of them live by are checked where they are broken: an
//! interrupt injected into a guest that cannot take one, or over an event
//! already on its way in, is an interrupt lost.

#![allow(clippy::new_without_default)]

/// hvarch's error, every variant of it.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Error {
    NoExtension,
    FirmwareDisabled,
    NoNestedPaging,
    NoMemory,
    EnableFailed,
    HostState,
    NoSuchCpu,
    NotImplemented,
    Unmapped,
    BadAddress,
    NoUnrestrictedGuest,
    NoHugePages,
    CommandLineTooLong,
}

impl core::fmt::Display for Error {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "{:?}", self)
    }
}

pub type Result<T> = core::result::Result<T, Error>;

/// The tunnel targets run serially; the platform targets never reach its
/// per-CPU send batches.
pub fn id() -> u32 {
    0
}

pub fn irq_save() -> usize {
    0
}

/// # Safety
/// The flags came from `irq_save` above.
pub unsafe fn irq_restore(_flags: usize) {}

pub struct PreemptOff;

thread_local! {
    static PREEMPT_OFF: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

impl PreemptOff {
    pub fn take() -> Self {
        PREEMPT_OFF.with(|held| held.set(held.get() + 1));
        Self
    }
}

impl Drop for PreemptOff {
    fn drop(&mut self) {
        PREEMPT_OFF.with(|held| held.set(held.get() - 1));
    }
}

pub fn preempt_off() -> bool {
    PREEMPT_OFF.with(|held| held.get() != 0)
}

pub fn count() -> u32 {
    1
}

pub use crate::cpu_set::CpuSet;

pub fn hardware_id(cpu: u32) -> u32 {
    cpu
}

pub fn online_mask() -> CpuSet {
    CpuSet::one(id() as usize)
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Vendor {
    Svm,
    Vmx,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Ext {
    Svm,
    Vmx,
}

pub struct Caps {
    vendor: Vendor,
}

impl Caps {
    pub fn vendor(&self) -> Vendor {
        self.vendor
    }
    /// 2 MiB entries in the nested table: what the fuzzer's memory makes no
    /// difference of, keeping every region as pages it was written in.
    pub fn nested_2m(&self) -> bool {
        true
    }
}

#[path = "../../../../src/crates/hypervisor/hvarch/src/x86/svm/vmcb.rs"]
pub mod vmcb;

#[path = "../../../../src/crates/hypervisor/hvarch/src/x86/kick.rs"]
pub mod kick;

/// hvarch's own, as it is: the trait the world switch's loop answers an
/// exit through (`vm::Cpu::enter` below calls it as the backends do).
#[path = "../../../../src/crates/hypervisor/hvarch/src/x86/fast.rs"]
pub mod fast;

/// WRMSRs answered in the world switch's own loop (`vm::Cpu::enter`'s
/// script), over the run: what the stats line says.
pub static FAST_ANSWERED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// HLTs ended in the world switch's own loop (`FastExit::hlt`), over the run,
/// and those offered it -- HLTs the scripts made, and those of them the
/// backend's state let be offered.
pub static FAST_HLTS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
pub static HLTS_MADE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
pub static HLTS_OFFERED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Whether the WRMSR of `value` at `rip` is offered to the fast path: three
/// in four, so that the run loop's own answer to the same writes is driven
/// too -- by the write itself, so that an input makes the same choices
/// whatever ran before it.
pub(crate) fn fast_turn(value: u64, rip: u64) -> bool {
    (value ^ rip.rotate_left(17)).wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 62 != 0
}

/// How often the clock reaches the deadline `timer_at` is asked for as it
/// is asked -- the edge coming between a vCPU's look at it and the arming,
/// a few hundred nanoseconds on a host: one call in this many.
const EDGE_IN_THE_ARMING: u64 = 16;

thread_local! {
    static TIMER_CALLS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// `kcore::cpu::timer_at`: the host CPU's own timer armed to interrupt it by
/// `deadline_ns` -- the vCPU on this thread, entered, leaves its guest at it
/// with a host interrupt's exit, as on a host (`vm::Cpu::enter`). Nothing
/// for a deadline past, as the kernel has it -- and now and then the
/// deadline passed as it is armed, as a host's call takes time.
pub fn timer_at(deadline_ns: u64) {
    let calls = TIMER_CALLS.with(|c| {
        c.set(c.get() + 1);
        c.get()
    });
    if calls % EDGE_IN_THE_ARMING == 0 {
        crate::time::reach(deadline_ns);
    }
    vm::arm_timer(deadline_ns);
}

/// `kcore::cpu::kick`: the IPI that takes a vCPU out of its guest -- one in
/// it, or past `Kick::entering` with interrupts off, leaves it at its next
/// step (`KICKED`); one outside takes it in the host and ends it.
pub fn kick(cpu: u32) {
    let Some(i) = usize::try_from(cpu).ok().filter(|&i| i < NOTIFY_CPUS) else { return };
    if IN_GUEST[i].load(std::sync::atomic::Ordering::SeqCst) {
        KICKED[i].store(true, std::sync::atomic::Ordering::SeqCst);
    }
}

/// `kcore::cpu::notify`: the posted-interrupt notification, which the CPU
/// model takes in the guest (`vm::Cpu::enter`) -- if it reached a CPU in
/// its guest or on its way in with interrupts off (`IN_GUEST`), as a real
/// one is taken there; else it is a host interrupt the host ends, and lost,
/// as a real one is. Kick::notify once sent it from `prepare` on, with the
/// host's interrupts still on: the guest then ran with an interrupt posted
/// and nothing to take it, which this model let pass.
pub fn notify(cpu: u32) {
    let Some(i) = usize::try_from(cpu).ok().filter(|&i| i < NOTIFY_CPUS) else { return };
    if IN_GUEST[i].load(std::sync::atomic::Ordering::SeqCst) {
        NOTIFIED[i].store(true, std::sync::atomic::Ordering::SeqCst);
    } else {
        NOTIFICATIONS_LOST.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }
}

const NOTIFY_CPUS: usize = 64;
/// Per CPU of the model: in its guest, or past `Kick::entering` on its way
/// in -- interrupts off, where a notification is the guest's.
static IN_GUEST: [std::sync::atomic::AtomicBool; NOTIFY_CPUS] =
    [const { std::sync::atomic::AtomicBool::new(false) }; NOTIFY_CPUS];
/// A notification taken in the guest and not yet processed.
static NOTIFIED: [std::sync::atomic::AtomicBool; NOTIFY_CPUS] =
    [const { std::sync::atomic::AtomicBool::new(false) }; NOTIFY_CPUS];
/// A kick taken in the guest: an exit at its next step.
static KICKED: [std::sync::atomic::AtomicBool; NOTIFY_CPUS] =
    [const { std::sync::atomic::AtomicBool::new(false) }; NOTIFY_CPUS];
/// Notifications that found their CPU outside its guest: the host's.
pub static NOTIFICATIONS_LOST: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// The model's CPU `me` in its guest from here (`true`) -- or out of it, a
/// notification it had not processed then the host's to end.
fn in_guest(me: usize, now: bool) {
    if me < NOTIFY_CPUS {
        IN_GUEST[me].store(now, std::sync::atomic::Ordering::SeqCst);
        if !now {
            NOTIFIED[me].store(false, std::sync::atomic::Ordering::SeqCst);
            KICKED[me].store(false, std::sync::atomic::Ordering::SeqCst);
        }
    }
}

#[path = "../../../../src/crates/hypervisor/hvarch/src/x86/tsc.rs"]
pub mod tsc;
#[path = "../../../../src/crates/hypervisor/hvarch/src/x86/xstate.rs"]
pub mod xstate;

pub mod x86 {
    pub use crate::cpu::tsc;
    pub fn tsc_controls() -> (bool, bool) { (true, cpu::has_multiplier()) }

    pub use crate::cpu::xstate;
    pub use crate::cpu::fast;

    pub mod cpu {
        use std::sync::atomic::{AtomicU64, Ordering};

        /// A host CPU's CPUID leaf, as policy.rs asks for one.
        #[derive(Clone, Copy, Debug)]
        pub struct CpuidResult {
            pub eax: u32,
            pub ebx: u32,
            pub ecx: u32,
            pub edx: u32,
        }

        /// What every AMD64 CPU's leaf 1 EDX has: FPU, DE, PSE, TSC, MSR,
        /// PAE, MCE, CX8, APIC, SEP, MTRR, PGE, MCA, CMOV, PAT, PSE-36,
        /// CLFLUSH, MMX, FXSR, SSE and SSE2. A host without PAE has no long
        /// mode, and its guest's CR4 -- PAE set from its start -- could take
        /// no write at all.
        const AMD64_LEAF1_EDX: u32 = 0x078B_FBFD;

        /// The host CPU the policy asks about: one an input, set before the
        /// input makes a guest (`set_host`) -- which vendor's, the top of
        /// each range of leaves, and every bit of every leaf made up from
        /// it, so that over a campaign each bit is the host's now and then,
        /// and the policy has to keep from a guest every one it does not
        /// name.
        static HOST: AtomicU64 = AtomicU64::new(0);

        /// The tops of the basic and the extended range a host may have:
        /// Zen 2's (0x10 and 0x8000_001F), Raptor Lake's (0x20 and
        /// 0x8000_0008), Zen 4's (0x10 and 0x8000_0028), and around them --
        /// below the policy's own tops and above.
        const BASIC_TOPS: [u32; 6] = [0x0D, 0x10, 0x15, 0x16, 0x20, 0x28];
        const EXT_TOPS: [u32; 5] = [0x8000_0008, 0x8000_001F, 0x8000_0021, 0x8000_0026, 0x8000_0028];

        pub fn set_host(seed: u64) {
            HOST.store(seed, Ordering::Relaxed);
        }

        fn host() -> u64 {
            HOST.load(Ordering::Relaxed)
        }

        /// Whether this input's host is an Intel CPU; an AMD one otherwise.
        pub fn has_multiplier() -> bool { host() == TILE_HOST }

        pub fn host_is_intel() -> bool {
            host() & 1 != 0
        }

        pub fn vendor_id() -> [u8; 12] {
            if host_is_intel() { *b"GenuineIntel" } else { *b"AuthenticAMD" }
        }

        /// Whether the host runs its string instructions fast: an Intel
        /// host's choice, made up with the rest of it.
        pub fn fast_strings() -> bool {
            host_is_intel() && host() & 2 != 0
        }

        /// An Intel host's VMX secondary controls `enable RDTSCP` and
        /// `enable INVPCID`: there or not, made up with the rest of it.
        pub fn vmx_rdtscp_invpcid() -> (bool, bool) {
            (host() & (1 << 46) != 0, host() & (1 << 47) != 0)
        }

        /// The microcode revision an Intel host runs, made up with the rest
        /// of it; 0 on an AMD one, as the kernel's answers.
        pub fn microcode_revision() -> u32 {
            if host_is_intel() { (host() >> 13) as u32 } else { 0 }
        }

        /// The host's IA32_ARCH_CAPABILITIES, where its CPUID offers it (leaf
        /// 7, EDX bit 29): every bit made up with the rest of the host.
        pub fn arch_capabilities() -> Option<u64> {
            const EDX_ARCH_CAPABILITIES: u32 = 1 << 29;
            if cpuid_count(7, 0)?.edx & EDX_ARCH_CAPABILITIES == 0 {
                return None;
            }
            Some(host().rotate_left(29) ^ 0x5851_F42D_4C95_7F2D)
        }

        /// The host's TSC: a count that goes up with every read.
        pub fn rdtsc() -> u64 {
            static TSC: AtomicU64 = AtomicU64::new(0);
            TSC.fetch_add(1, Ordering::Relaxed)
        }

        /// The tops of this input's host's two ranges.
        pub fn host_tops() -> (u32, u32) {
            if host() == IVY_HOST { return (0xd, 0x8000_0008); }
            if host() | 1 == TILE_HOST { return (0x20, 0x8000_0008); }
            let h = host();
            (BASIC_TOPS[(h >> 4) as usize % BASIC_TOPS.len()], EXT_TOPS[(h >> 8) as usize % EXT_TOPS.len()])
        }

        // Intel with AVX state and the Ivy Bridge instruction set.
        pub const IVY_HOST: u64 = 1 | (2 << 40);

        // An explicit model for wide-profile tests, with gaps for MPX
        // and PKRU in the standard XSAVE layout.
        pub const TILE_HOST: u64 = 1 | (2 << 40) | (1 << 44) | (4 << 4);

        pub fn cpuid_count(leaf: u32, sub: u32) -> Option<CpuidResult> {
            let (basic_top, ext_top) = host_tops();
            let (base, top) = if leaf >= 0x8000_0000 { (0x8000_0000, ext_top) } else { (0, basic_top) };
            if leaf > top {
                return None;
            }
            let mut h = (u64::from(leaf) << 32 | u64::from(sub)) ^ 0x9E37_79B9_7F4A_7C15 ^ host().rotate_left(17);
            let mut word = || {
                h = (h ^ (h >> 31)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
                h = h ^ (h >> 29);
                h as u32
            };
            let mut r = CpuidResult { eax: word(), ebx: word(), ecx: word(), edx: word() };
            if leaf == base {
                /* The top of the range, and the vendor -- which AMD's
                 * extended range says again and Intel's does not. */
                let v = vendor_id();
                let word = |i: usize| u32::from_le_bytes([v[i], v[i + 1], v[i + 2], v[i + 3]]);
                let says = base == 0 || !host_is_intel();
                r = CpuidResult { eax: top, ebx: if says { word(0) } else { 0 }, ecx: if says { word(8) } else { 0 },
                                  edx: if says { word(4) } else { 0 } };
            }
            if leaf == 1 {
                r.edx |= AMD64_LEAF1_EDX;
            }
            /* XSAVE's leaves as a CPU with it has them, now and then -- on
             * half of the hosts with AVX as well: the components in leaf
             * 0xD, and AVX's where every CPU with it puts it -- for `fp`'s
             * `offered` to find, as hvarch's finds them on a CPU. */
            let xsave = xsave_level();
            if xsave >= XSAVE_SSE {
                match (leaf, sub) {
                    (1, _) => r.ecx |= ECX_XSAVE | if xsave >= XSAVE_AVX { ECX_AVX } else { 0 },
                    (0xD, 0) => {
                        r.eax |= 0b11 | if xsave >= XSAVE_AVX { 0b100 } else { 0 };
                    }
                    (0xD, 2) if xsave >= XSAVE_AVX => {
                        r.eax = AVX_BYTES;
                        r.ebx = AVX_OFFSET;
                    }
                    _ => {}
                }
            }
            /* PKU and PKRU's component as a CPU with them has them, now and
             * then -- Intel's offset or AMD's, and once in a while a size no
             * CPU gives it -- for `fp`'s `offered` to take or leave. */
            if host() & HOST_PKU != 0 {
                match (leaf, sub) {
                    (7, 0) => r.ecx |= ECX7_PKU,
                    (0xD, 0) => r.eax |= XCR0_PKRU_BIT,
                    (0xD, 9) => {
                        r.eax = if host() & HOST_PKRU_ODD != 0 { r.eax } else { PKRU_BYTES };
                        r.ebx = if host() & HOST_PKRU_AMD != 0 { PKRU_OFFSET_AMD } else { PKRU_OFFSET_INTEL };
                        r.ecx &= 0b10;
                        r.edx = 0;
                    }
                    _ => {}
                }
            }
            // Baseline features of the two Intel hosts match. The newer
            // host has different address widths, mitigations and leaf ranges.
            if host() == IVY_HOST || host() | 1 == TILE_HOST {
                match (leaf, sub) {
                    (1, _) => r.edx = !0,
                    (0x8000_0001, _) => r.edx = (1 << 29) | (1 << 26) | (1 << 20) | (1 << 11),
                    (0x8000_0007, _) => r.edx = 1 << 8,
                    (0x8000_0008, _) => r.eax = if host() == IVY_HOST { 0x302e } else { 0x3934 },
                    _ => {}
                }
            }
            if host() == IVY_HOST {
                match (leaf, sub) {
                    (1, _) => { r.eax = 0x306e4; r.ecx = 0x769a_2203; }
                    (7, _) => r = CpuidResult { eax: 0, ebx: if sub == 0 { 0x281 } else { 0 }, ecx: 0, edx: if sub == 0 { 0x8c00_0400 } else { 0 } },
                    (0xd, 0) => { r.eax = 7; r.edx = 0; }
                    (0xd, 1) => r.eax = 1,
                    (0x8000_0001, _) => r.ecx = 1,
                    _ => {}
                }
            }
            if host() | 1 == TILE_HOST {
                match (leaf, sub) {
                    (0, _) => r.eax = 0x20,
                    (1, _) | (0x8000_0001, _) => r.ecx = u32::MAX,
                    (7, 0) => r = CpuidResult { eax: 2, ebx: !0, ecx: !0, edx: !0 },
                    (7, 1) => r = CpuidResult { eax: !0, ebx: !0, ecx: !0, edx: !0 },
                    (0xD, 1) => r.eax = 0x1f,
                    (0xD, 5 | 6 | 7 | 17 | 18) => {
                        let (eax, ebx) = match sub {
                            5 => (64, 1088), 6 => (512, 1152), 7 => (1024, 1664),
                            17 => (64, 2752), _ => (8192, 2816),
                        };
                        r = CpuidResult { eax, ebx, ecx: if sub == 18 { 6 } else { 2 }, edx: 0 };
                    }
                    (0x1D, 1) => r = CpuidResult { eax: 0x4002000, ebx: 0x80040, ecx: 16, edx: 0 },
                    (0x1E, 0) => r.ebx = 0x4010,
                    _ => {}
                }
            }
            Some(r)
        }

        /* PKU: leaf 7 ECX's, XCR0's bit, PKRU's size and its offsets on an
         * Intel CPU and an AMD one; and which host has it, where, and with a
         * size no CPU gives it. */
        const ECX7_PKU: u32 = 1 << 3;
        const XCR0_PKRU_BIT: u32 = 1 << 9;
        const PKRU_BYTES: u32 = 8;
        const PKRU_OFFSET_INTEL: u32 = 2688;
        const PKRU_OFFSET_AMD: u32 = 2432;
        const HOST_PKU: u64 = 1 << 44;
        const HOST_PKRU_AMD: u64 = 1 << 45;
        const HOST_PKRU_ODD: u64 = 1 << 48;

        /* Leaf 1 ECX's XSAVE and AVX, and AVX's component's size and offset
         * in leaf 0xD. */
        const ECX_XSAVE: u32 = 1 << 26;
        const ECX_AVX: u32 = 1 << 28;
        const AVX_BYTES: u32 = 256;
        const AVX_OFFSET: u32 = 576;
        /// What of XSAVE this input's host has for certain: nothing but what
        /// its made-up leaves say, the x87 and SSE components, or AVX's too.
        const XSAVE_SSE: u64 = 1;
        const XSAVE_AVX: u64 = 2;
        fn xsave_level() -> u64 {
            (host() >> 40) & 3
        }
    }

    /// hvarch's: what of RDTSCP, RDPID and INVPCID runs in a guest --
    /// what this input's host's leaves have, and on an Intel host, whose
    /// guests VT-x runs, what its secondary controls let run, made up with
    /// the rest of it; on an AMD host all of what the leaves have, as AMD-V
    /// runs them.
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub struct Offers {
        pub rdtscp: bool,
        pub rdpid: bool,
        pub invpcid: bool,
    }

    pub fn offers() -> Offers {
        let ext1 = cpu::cpuid_count(0x8000_0001, 0);
        let leaf7 = cpu::cpuid_count(7, 0);
        let (rdtscp, invpcid) = if cpu::host_is_intel() { cpu::vmx_rdtscp_invpcid() } else { (true, true) };
        Offers {
            rdtscp: rdtscp && ext1.is_some_and(|r| r.edx & (1 << 27) != 0),
            rdpid: rdtscp && leaf7.is_some_and(|r| r.ecx & (1 << 22) != 0),
            invpcid: invpcid && leaf7.is_some_and(|r| r.ebx & (1 << 10) != 0),
        }
    }

    /// hvarch's `spec`, as the policy sees it: what of IA32_SPEC_CTRL and
    /// IA32_PRED_CMD a guest may write -- every control this input's host's
    /// leaves name, Intel's and AMD's both, as hvarch's `cpu_controls` finds
    /// them in a CPU's.
    pub mod spec {
        use super::cpu;

        #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
        pub struct Controls {
            pub spec_ctrl: u64,
            pub pred_cmd: u64,
        }

        pub fn guest_controls() -> Controls {
            let has = |yes: bool, bits: u64| if yes { bits } else { 0 };
            let structured = cpu::cpuid_count(7, 0);
            let edx = structured.map_or(0, |r| r.edx);
            let edx2 = match structured {
                Some(r) if r.eax >= 2 => cpu::cpuid_count(7, 2).map_or(0, |r| r.edx),
                _ => 0,
            };
            let sizes = cpu::cpuid_count(0x8000_0008, 0).map_or(0, |r| r.ebx);
            let features2 = cpu::cpuid_count(0x8000_0021, 0).map_or(0, |r| r.eax);
            let bit = |word: u32, b: u32| word & (1 << b) != 0;
            Controls {
                spec_ctrl: has(bit(edx, 26) || bit(sizes, 14), 1 << 0)
                    | has(bit(edx, 27) || bit(sizes, 15), 1 << 1)
                    | has(bit(edx, 31) || bit(sizes, 24), 1 << 2)
                    | has(bit(edx2, 0) || bit(sizes, 28), 1 << 7)
                    | has(bit(edx2, 1), (1 << 3) | (1 << 4))
                    | has(bit(edx2, 2), (1 << 5) | (1 << 6))
                    | has(bit(edx2, 3), 1 << 8)
                    | has(bit(edx2, 4), 1 << 10),
                pred_cmd: has(bit(edx, 26) || bit(sizes, 12), 1 << 0) | has(bit(features2, 27), 1 << 7),
            }
        }
    }

    /// hvarch's `fp`, as the policy and the run loop see it: the XCR0
    /// components a guest is offered, found in this input's host's leaves
    /// as hvarch's `supported` finds them in a CPU's -- XSAVE, the x87 and
    /// SSE in leaf 0xD, and AVX where leaf 1 has it, leaf 0xD names it and
    /// puts it at 576, 256 bytes long.
    pub mod fp {
        use super::cpu;

        pub const XCR0_X87: u64 = 1 << 0;
        pub const XCR0_SSE: u64 = 1 << 1;
        pub const XCR0_AVX: u64 = 1 << 2;
        pub const XCR0_PKRU: u64 = 1 << 9;

        pub fn supported() -> u64 { offered() }

        pub fn offered() -> u64 {
            const ECX_XSAVE: u32 = 1 << 26;
            const ECX_AVX: u32 = 1 << 28;
            let Some(features) = cpu::cpuid_count(1, 0) else { return 0 };
            if features.ecx & ECX_XSAVE == 0 {
                return 0;
            }
            let Some(components) = cpu::cpuid_count(0xD, 0) else { return 0 };
            let has = u64::from(components.eax) | u64::from(components.edx) << 32;
            if has & (XCR0_X87 | XCR0_SSE) != XCR0_X87 | XCR0_SSE {
                return 0;
            }
            let fits = cpu::cpuid_count(0xD, 2).map_or(false, |c| c.eax == 256 && c.ebx == 576);
            let avx = features.ecx & ECX_AVX != 0 && has & XCR0_AVX != 0 && fits;
            let pkru_fits = cpu::cpuid_count(0xD, 9).map_or(false, |c| c.eax == 8 && c.ebx >= 832);
            let pkru = has & XCR0_PKRU != 0 && pkru_fits
                && cpu::cpuid_count(7, 0).map_or(false, |c| c.ecx & (1 << 3) != 0);
            XCR0_X87 | XCR0_SSE | if avx { XCR0_AVX } else { 0 } | if pkru { XCR0_PKRU } else { 0 }
        }
    }

    pub mod svm {
        pub use crate::cpu::vmcb;

        pub const MSR_VM_CR: u32 = 0xC001_0114;
        pub const VM_CR_LOCK: u64 = 1 << 3;
        pub const VM_CR_SVMDIS: u64 = 1 << 4;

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

        /// hvarch's own, as it is (`hypervisor/hvarch/src/x86/kick.rs`).
        pub use crate::cpu::kick::Kick;

        /// hvarch's: an entry's world switch as the cycle counter saw it,
        /// for its `hv_exit` record -- here, as the fuzzer's clock has it.
        #[derive(Clone, Copy, Default, Debug)]
        pub struct Run {
            pub entered: u64,
            pub exited: u64,
            pub before: u64,
        }

        impl Run {
            pub fn next(&mut self, timed: bool, entered: u64, exited: u64) {
                if timed {
                    *self = Run { entered, exited, before: self.exited };
                } else if self.exited != 0 {
                    *self = Run::default();
                }
            }
        }
    }

    /// hvarch's posted-interrupt descriptor: the same atomics, as the run
    /// loop and the posting CPUs use it.
    pub mod vmx {
        use std::sync::atomic::{AtomicU64, Ordering};

        /// What the run loop's trace names of VT-x's exit reasons: the
        /// monitor trap flag's, a step past a split lock's (`tp.rs`). The
        /// VMCS's module itself is VMREAD and VMWRITE, the host's to run.
        pub mod vmcs {
            pub mod reason {
                pub const MONITOR_TRAP_FLAG: u32 = 37;
            }
        }

        pub struct PostedInterrupts {
            pir: [AtomicU64; 4],
            control: AtomicU64,
        }

        const PI_ON: u64 = 1;

        impl PostedInterrupts {
            pub fn new() -> PostedInterrupts {
                PostedInterrupts { pir: [const { AtomicU64::new(0) }; 4], control: AtomicU64::new(0) }
            }
            pub fn post(&self, vector: u8) -> bool {
                self.pir[usize::from(vector / 64)].fetch_or(1 << (vector % 64), Ordering::SeqCst);
                self.control.fetch_or(PI_ON, Ordering::SeqCst) & PI_ON == 0
            }
            pub fn take(&self) -> Option<[u64; 4]> {
                if self.control.fetch_and(!PI_ON, Ordering::SeqCst) & PI_ON == 0 {
                    return None;
                }
                let mut words = [0u64; 4];
                for (w, p) in words.iter_mut().zip(self.pir.iter()) {
                    *w = p.swap(0, Ordering::SeqCst);
                }
                Some(words)
            }
            /// The model's: whether a notification is outstanding.
            pub fn outstanding(&self) -> bool {
                self.control.load(Ordering::SeqCst) & PI_ON != 0
            }
        }
    }
}

/// hv's own `svm`: the exits as the backends decode them -- hv's `exit.rs`
/// itself -- and the start states, as they are there.
pub mod svm {
    pub use crate::exit::{Exit, Instr, Io};

    /* svm.rs's, which state.rs reads a CPU's state by. */
    pub const CR0_PE: u64 = 1 << 0;
    pub const CR0_NW: u64 = 1 << 29;
    pub const CR0_CD: u64 = 1 << 30;
    pub const CR0_PG: u64 = 1 << 31;
    pub const CR4_PAE: u64 = 1 << 5;
    pub const EFER_LME: u64 = 1 << 8;
    pub const EFER_LMA: u64 = 1 << 10;
    pub const EFER_SVME: u64 = 1 << 12;

    #[derive(Clone, Copy, Debug, Default)]
    pub struct LongMode {
        pub entry: u64,
        pub stack: u64,
        pub cr3: u64,
        pub gdt: u64,
        pub gdt_limit: u16,
        pub idt_limit: u16,
        pub code_selector: u16,
        pub data_selector: u16,
        pub tss_selector: u16,
        pub tss: u64,
    }

    /// As svm.rs's: a PVH image's 32-bit entry.
    #[derive(Clone, Copy, Debug, Default)]
    pub struct ProtectedMode {
        pub entry: u32,
    }
}

pub mod machine {
    use crate::{Caps, Ext, Result, Vendor};

    pub struct Machine {
        caps: Caps,
        /// VT-x's: its CPUs have a virtual APIC, and posted-interrupt
        /// processing -- what the target makes up of a machine.
        pub vapic: bool,
        pub posted: bool,
    }

    impl Machine {
        pub fn new(vendor: Vendor) -> Machine {
            Machine { caps: Caps { vendor }, vapic: false, posted: false }
        }
        pub fn caps(&self) -> &Caps {
            &self.caps
        }
        pub fn ext(&self) -> Result<Ext> {
            Ok(match self.caps.vendor {
                Vendor::Svm => Ext::Svm,
                Vendor::Vmx => Ext::Vmx,
            })
        }
    }
}

pub mod vm {
    use std::cell::Cell;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};

    use crate::machine::Machine;
    use crate::memory::GuestMemory;
    use crate::svm::{Exit, Io, LongMode, ProtectedMode};
    use crate::x86::svm::vmcb::{attrib, Save, Segment, Vmcb};
    use crate::x86::svm::{GuestRegs, Kick};

    #[derive(Clone, Copy, Debug)]
    pub enum Refusal {
        Vmcb(&'static str),
        NotOn(u32),
        FiveLevelPaging(u32),
        Flush(u32),
        NotItsMemory,
        Controls { cpu: u32, field: &'static str, missing: u32 },
        Xstate { cpu: u32, xcr0: u64 },
    }

    /// An event on its way into the guest.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum Event {
        Interrupt(u8),
        Nmi,
        Exception(u8),
    }

    const XSAVE_XMM_AT: usize = 160;
    const RFLAGS_IF: u64 = 1 << 9;
    const EFER_LMA: u64 = 1 << 10;
    const CR4_PSE: u64 = 1 << 4;
    const CR4_PAE: u64 = 1 << 5;
    const CR4_MCE: u64 = 1 << 6;
    const CR4_PGE: u64 = 1 << 7;
    /// DR6 and DR7 as reset leaves them, as both backends start a CPU.
    const DR6_RESET: u64 = 0xFFFF_0FF0;
    const DR7_RESET: u64 = 0x400;

    /// A guest CPU's state, as the run loop sees it through a backend.
    pub struct Backend {
        save: Save,
        regs: GuestRegs,
        /// Queued for the next entry.
        pub event: Option<Event>,
        pub irq_window: bool,
        /// The class a lowering of the task priority below is to exit at.
        pub tpr_window: u8,
        pub nmi_window: bool,
        /// The last exit's #AC a split lock of the guest's under the host's
        /// detection, and a step past one asked for -- its MTF exit
        /// (`Exit::Stepped`) the script's to give.
        pub split_lock: bool,
        pub stepping: bool,
        /// In the shadow of an STI or a MOV SS.
        pub shadow: bool,
        /// In its NMI handler: no NMI until its IRET.
        pub nmi_masked: bool,
        cr8: u8,
        /// Every event the guest took, in order.
        pub taken: Vec<Event>,
        /// VT-x's, as the machine's vendor says: whose exits name the
        /// register of a `mov` of a control or a debug register, and the
        /// instruction's length (`exit_len`), where AMD-V's have it decoded.
        vmx: bool,
        /// The length of the instruction the guest stopped at, as a VT-x
        /// exit says it: set by the script with the exit.
        exit_len: u64,
        /// The CR4 the guest believes it has, as svm.rs keeps it: the
        /// register, `save.cr4`, has MCE besides.
        cr4: u64,
        /// The guest's DR0-DR3, as svm.rs keeps them apart from the CPU's.
        debug_addrs: [u64; 4],
        /// The guest's XCR0, as hvarch's `GuestFp` keeps it: the x87 alone
        /// out of reset, and whatever XSETBV the run loop performed made it.
        xcr0: u64,
        /// The guest's TSC_AUX and IA32_SPEC_CTRL, as hvarch's `GuestMsrs`
        /// keeps them: 0 out of reset, and whatever WRMSR the run loop
        /// performed made them; and the IBPBs it asked for.
        tsc_aux: u64,
        spec_ctrl: u64,
        ibpbs: u64,
        /// VT-x's virtual APIC, as the machine is said to have one: CR8 its
        /// VTPR, never an exit, and while the run loop has virtual-interrupt
        /// delivery on (`apicv`), this model is the CPU that delivers VIRR's
        /// interrupts, performs the guest's EOIs, TPR writes and self-IPIs,
        /// and stops it after an EOI the EOI-exit bitmap names.
        pub vapic: bool,
        apicv: bool,
        virr: [u32; 8],
        visr: [u32; 8],
        vtpr: u8,
        eoi_exit: [u64; 4],
        /// Entered with virtual-interrupt delivery on, and what the CPU did
        /// not yet taken back (`take_apic`); and what was, for the next
        /// load to keep -- every request and service the CPU left, but
        /// across an INIT.
        apicv_entered: bool,
        stored: Option<([u32; 8], [u32; 8])>,
        /// Posted interrupts, as the machine is said to have them: where the
        /// run loop's CPUs post this one's, which the model takes into VIRR
        /// when the vCPU's turn comes in its guest with virtual-interrupt
        /// delivery on, and exits for otherwise, as a notification does.
        pub pi_capable: bool,
        posted: Option<Arc<crate::x86::vmx::PostedInterrupts>>,
        /// What its TSC is ahead of the host's, as both backends keep it.
        tsc_offset: u64,
        /// Hyper-V flush requests answered before an entry.
        pub flushes: u64,
        /// Its XSAVE area as a state carries it: nothing this model runs
        /// uses, carried as it was given.
        fp_area: Vec<u8>,
    }

    /// What the modelled virtual APIC did, for `HV_FUZZ_STATS`.
    pub static APICV: Mutex<std::collections::BTreeMap<&'static str, u64>> =
        Mutex::new(std::collections::BTreeMap::new());

    fn apicv_did(what: &'static str) {
        *APICV.lock().unwrap_or_else(|e| e.into_inner()).entry(what).or_insert(0) += 1;
    }

    impl Default for Backend {
        fn default() -> Backend {
            Backend::new()
        }
    }

    impl Backend {
        pub fn restrict_cpu(&mut self, _: u64, _: u64) -> crate::Result<()> { Ok(()) }

        pub fn configure_simd(&mut self, profile: crate::place::Simd) -> crate::Result<()> {
            if profile == crate::place::Simd::Legacy { Ok(()) } else { Err(crate::Error::HostState) }
        }
        pub fn xfd(&mut self) -> (u64, u64) { (0, 0) }
        pub fn set_xfd(&mut self, _: u32, _: u64) -> bool { false }

        fn new() -> Backend {
            let vmcb: Vmcb = crate::pod::zeroed();
            Backend {
                save: vmcb.save,
                regs: GuestRegs::default(),
                event: None,
                irq_window: false,
                tpr_window: 0,
                nmi_window: false,
                split_lock: false,
                stepping: false,
                shadow: false,
                nmi_masked: false,
                cr8: 0,
                taken: Vec::new(),
                vmx: false,
                exit_len: 0,
                cr4: 0,
                debug_addrs: [0; 4],
                xcr0: crate::x86::fp::XCR0_X87,
                tsc_aux: 0,
                spec_ctrl: 0,
                ibpbs: 0,
                vapic: false,
                apicv: false,
                virr: [0; 8],
                visr: [0; 8],
                vtpr: 0,
                eoi_exit: [0; 4],
                apicv_entered: false,
                stored: None,
                pi_capable: false,
                posted: None,
                tsc_offset: 0,
                flushes: 0,
                fp_area: vec![0; 832],
            }
        }

        pub fn fp_area(&self) -> &[u8] {
            &self.fp_area
        }

        pub fn xmm_word(&self, index: usize) -> Option<u64> {
            let at = index.checked_mul(8)?.checked_add(XSAVE_XMM_AT)?;
            let end = at.checked_add(8)?;
            Some(u64::from_le_bytes(self.fp_area.get(at..end)?.try_into().ok()?))
        }

        pub fn set_xmm_words(&mut self, words: &[u64]) {
            for (i, word) in words.iter().take(12).enumerate() {
                let at = XSAVE_XMM_AT + i * 8;
                self.fp_area[at..at + 8].copy_from_slice(&word.to_le_bytes());
            }
        }

        /// As svm.rs's and vmx.rs's: its registers and what is on its way
        /// in, for a VM's state -- the save area's read by state.rs, as the
        /// backends' are, the rest from this model's own.
        pub fn save_regs(&mut self) -> vmstate::Result<vmstate::Regs> {
            let mut r = vmstate::Regs::zeroed();
            crate::state::save_common(&self.save, &self.regs, &mut r);
            r.cr4 = self.cr4;
            r.cr8 = self.cr8();
            r.dr = self.debug_addrs;
            r.tsc_aux = self.tsc_aux;
            r.spec_ctrl = self.spec_ctrl;
            r.xcr0 = self.xcr0;
            r.xsave = self.fp_area.clone();
            r.event = self.event.map(|e| match e {
                Event::Interrupt(v) => vmstate::Event { kind: vmstate::EventKind::External, vector: v, error: None },
                Event::Nmi => vmstate::Event { kind: vmstate::EventKind::Nmi, vector: 2, error: None },
                Event::Exception(v) => vmstate::Event {
                    kind: vmstate::EventKind::Exception, vector: v,
                    error: (vmstate::ERROR_CODE_VECTORS & (1 << (v % 32)) != 0).then_some(0),
                },
            });
            r.shadow = self.shadow;
            r.nmi_blocked = self.nmi_masked;
            Ok(r)
        }

        /// As the backends': made what `r` says, checked by state.rs.
        pub fn restore_regs(&mut self, r: &vmstate::Regs) -> vmstate::Result<()> {
            if r.pending_debug != 0 {
                return Err(vmstate::Error("debug exceptions pending"));
            }
            crate::state::restore_common(r, &mut self.save, &mut self.regs)?;
            self.save.efer |= crate::svm::EFER_SVME;
            self.save.cr4 = r.cr4 | CR4_MCE;
            self.cr4 = r.cr4;
            self.set_cr8(r.cr8);
            self.debug_addrs = r.dr;
            self.tsc_aux = r.tsc_aux;
            self.spec_ctrl = r.spec_ctrl;
            self.xcr0 = r.xcr0;
            self.fp_area = r.xsave.clone();
            self.event = r.event.map(|e| match e.kind {
                vmstate::EventKind::Nmi => Event::Nmi,
                vmstate::EventKind::Exception => Event::Exception(e.vector),
                _ => Event::Interrupt(e.vector),
            });
            self.shadow = r.shadow;
            self.nmi_masked = r.nmi_blocked;
            self.irq_window = false;
            self.nmi_window = false;
            self.tpr_window = 0;
            self.apicv_entered = false;
            self.stored = None;
            Ok(())
        }

        pub fn set_tsc_scale(&mut self, _: crate::x86::tsc::Scale) -> bool { true }

        pub fn set_tsc_offset(&mut self, offset: u64) {
            self.tsc_offset = offset;
        }

        pub fn tsc_offset(&self) -> u64 {
            self.tsc_offset
        }

        pub fn save(&self) -> &Save {
            &self.save
        }
        pub fn save_mut(&mut self) -> &mut Save {
            &mut self.save
        }
        pub fn save_and_regs_mut(&mut self) -> (&mut Save, &mut GuestRegs) {
            (&mut self.save, &mut self.regs)
        }
        pub fn regs(&self) -> &GuestRegs {
            &self.regs
        }
        pub fn regs_mut(&mut self) -> &mut GuestRegs {
            &mut self.regs
        }
        /// As vm.rs's: register `n`, set for an instruction performed for
        /// the guest.
        pub fn set_gpr(&mut self, n: u8, value: u64) {
            *crate::mmio::gpr_mut(&mut self.save, &mut self.regs, n) = value;
        }
        /// The script's: the length of the instruction its next exit stopped
        /// at, which VT-x's exit says.
        pub fn set_exit_len(&mut self, len: u64) {
            self.exit_len = len;
        }
        /// As vm.rs's: the length the exit says -- VT-x's -- or None.
        pub fn exit_insn_len(&self) -> Option<u64> {
            self.vmx.then_some(self.exit_len)
        }
        /// As svm.rs's and vmx.rs's: long mode active, and CS's L bit.
        pub fn in_64bit_code(&self) -> bool {
            self.save.efer & EFER_LMA != 0 && self.save.cs.attrib & attrib::L != 0
        }

        /// As svm.rs's: flat 64-bit code and data, paging on.
        pub fn long_mode(&mut self, l: &LongMode) {
            let flat = 0xFFFF_FFFF;
            let code = Segment {
                selector: l.code_selector,
                attrib: attrib::P | attrib::S | attrib::CODE | attrib::WRITE_OR_READ | attrib::ACCESSED | attrib::L
                    | attrib::G,
                limit: flat,
                base: 0,
            };
            let data = Segment {
                selector: l.data_selector,
                attrib: attrib::P | attrib::S | attrib::WRITE_OR_READ | attrib::ACCESSED | attrib::DB | attrib::G,
                limit: flat,
                base: 0,
            };
            let s = &mut self.save;
            s.cs = code;
            s.ds = data;
            s.es = data;
            s.ss = data;
            s.fs = data;
            s.gs = data;
            s.efer = (1 << 12) | (1 << 8) | (1 << 10);
            s.cr0 = 0x8005_0033;
            s.cr3 = l.cr3;
            s.cr4 = CR4_PAE | CR4_MCE;
            s.dr6 = DR6_RESET;
            s.dr7 = DR7_RESET;
            s.rip = l.entry;
            s.rsp = l.stack;
            s.rflags = 2;
            self.cr4 = CR4_PAE | CR4_MCE;
            self.debug_addrs = [0; 4];
        }

        /// As svm.rs's: the PVH entry -- flat 32-bit code and data, paging
        /// off, the guest's CR4 0 and the register's MCE.
        pub fn protected_mode(&mut self, p: &ProtectedMode) {
            let flat = 0xFFFF_FFFF;
            let code = Segment {
                selector: 0x10,
                attrib: attrib::P | attrib::S | attrib::CODE | attrib::WRITE_OR_READ | attrib::ACCESSED | attrib::DB
                    | attrib::G,
                limit: flat,
                base: 0,
            };
            let data = Segment {
                selector: 0x18,
                attrib: attrib::P | attrib::S | attrib::WRITE_OR_READ | attrib::ACCESSED | attrib::DB | attrib::G,
                limit: flat,
                base: 0,
            };
            let s = &mut self.save;
            s.cs = code;
            s.ds = data;
            s.es = data;
            s.ss = data;
            s.fs = data;
            s.gs = data;
            s.efer = 1 << 12;
            s.cr0 = 0x11;
            s.cr3 = 0;
            s.cr4 = CR4_MCE;
            s.dr6 = DR6_RESET;
            s.dr7 = DR7_RESET;
            s.rip = u64::from(p.entry);
            s.rsp = 0;
            s.rflags = 2;
            self.cr4 = 0;
            self.debug_addrs = [0; 4];
        }

        /// As svm.rs's: the CR4 the guest believes it has.
        pub fn cr4(&self) -> u64 {
            self.cr4
        }

        /// As svm.rs's and vmx.rs's: `value` the guest's CR4, and with MCE
        /// the register's -- held to what a write the run loop performed may
        /// be, by rules of the fuzzer's own: no bit the guest's CPUID does not
        /// offer, PAE kept in long mode, and the TLB flushed where a bit a CPU
        /// translates by changed.
        pub fn set_cr4(&mut self, value: u64, flush: bool) {
            let allowed = crate::policy::cr4_allowed();
            invariant!(value & !allowed == 0, "CR4 written with {:#x}: bits {:#x} the guest's CPUID does not offer",
                       value, value & !allowed);
            invariant!(self.save.efer & EFER_LMA == 0 || value & CR4_PAE != 0,
                       "CR4 written with {:#x}: PAE cleared in long mode", value);
            invariant!(flush || (self.cr4 ^ value) & (CR4_PSE | CR4_PAE | CR4_PGE) == 0,
                       "CR4 written from {:#x} to {:#x}, and the guest's TLB not flushed", self.cr4, value);
            self.cr4 = value;
            self.save.cr4 = value | CR4_MCE;
        }

        /// As svm.rs's and vmx.rs's: the CR4 the CPU runs the guest with.
        pub fn cr4_register(&self) -> u64 {
            self.save.cr4
        }

        /// The script's, under VT-x: a `mov` to CR4 the CPU performed itself,
        /// changing only bits the guest owns -- no exit, and what the next
        /// exit for a control register reads back.
        pub fn cpu_wrote_cr4(&mut self, value: u64) {
            invariant!(self.vmx, "a CR4 write the CPU performed without an exit, under AMD-V, which stops every one");
            self.cr4 = value;
            self.save.cr4 = value | CR4_MCE;
        }

        /// As svm.rs's: the guest's DR0-DR3.
        pub fn debug_addrs(&self) -> [u64; 4] {
            self.debug_addrs
        }

        /// As svm.rs's and vmx.rs's: `addrs` the guest's DR0-DR3.
        pub fn set_debug_addrs(&mut self, addrs: [u64; 4]) {
            self.debug_addrs = addrs;
        }

        /// As vm.rs's: `value` the guest's DR7 -- held to what DR7 can
        /// hold: bit 10 set, 12, 14, 15 and everything above 31 clear.
        pub fn set_dr7(&mut self, value: u64) {
            invariant!(value & 0x400 != 0 && value & !0xFFFF_2FFF == 0 && value >> 32 == 0,
                       "DR7 made {:#x}, which DR7 cannot hold", value);
            self.save.dr7 = value;
        }

        fn step(&mut self, len: u64) {
            self.save.rip = self.save.rip.wrapping_add(len);
            self.shadow = false;
        }
        pub fn skip_io(&mut self, io: &Io) {
            self.save.rip = io.next_rip;
            self.shadow = false;
        }
        pub fn skip_emulated(&mut self, len: u64) {
            self.step(len);
        }
        pub fn skip_cpuid(&mut self) {
            self.step(2);
        }
        pub fn skip_msr(&mut self) {
            self.step(2);
        }
        pub fn skip_vmmcall(&mut self) {
            self.step(3);
        }
        pub fn skip_hlt(&mut self) {
            self.step(1);
        }
        /// Whether a HLT is one vmx.rs's loop offers its fast path: with
        /// interrupts on in the guest, virtual-interrupt delivery on and
        /// posted interrupts in use, no window asked for, and nothing in
        /// VIRR.
        pub fn fast_hlt_offered(&self) -> bool {
            const RFLAGS_IF: u64 = 1 << 9;
            self.save().rflags & RFLAGS_IF != 0 && self.apicv && self.posted.is_some() && !self.irq_window
                && !self.nmi_window && self.virr.iter().all(|&w| w == 0)
        }
        pub fn skip_pause(&mut self) {
            self.step(2);
        }
        pub fn skip_wbinvd(&mut self) {
            self.step(2);
        }
        pub fn skip_xsetbv(&mut self) {
            self.step(3);
        }
        pub fn xcr0(&self) -> u64 {
            self.xcr0
        }
        /// As hvarch's `GuestFp::set_xcr0`: the x87 in it, AVX only with
        /// SSE, and nothing `fp::offered` does not offer -- false and
        /// nothing changed otherwise.
        pub fn set_xcr0(&mut self, value: u64) -> bool {
            use crate::x86::fp::{offered, XCR0_AVX, XCR0_SSE, XCR0_X87};
            let valid = value & XCR0_X87 != 0 && value & !offered() == 0
                && (value & XCR0_AVX == 0 || value & XCR0_SSE != 0);
            if valid {
                self.xcr0 = value;
            }
            valid
        }
        pub fn fp_loads(&self) -> u64 {
            0
        }
        /// As vm.rs's: the guest's MSRs its save area does not hold.
        pub fn own_msrs(&self) -> crate::policy::Own {
            crate::policy::Own { tsc_aux: self.tsc_aux, spec_ctrl: self.spec_ctrl, ibpbs: self.ibpbs,
                                 tsc_scale: Default::default(), named: false, tsc_offset: self.tsc_offset, mtrrs: vmstate::Mtrrs::default() }
        }
        /// As vm.rs's, over hvarch's `GuestMsrs::set`: held to what the MSRs
        /// can hold -- a value the policy took that an entry's WRMSR of it
        /// would fault on in the host is a finding, not a #GP -- and an IBPB
        /// asked for one at a time, where the CPU has one.
        pub fn set_own_msrs(&mut self, own: &crate::policy::Own) -> bool {
            invariant!(own.tsc_aux >> 32 == 0, "TSC_AUX made {:#x}, which the MSR cannot hold", own.tsc_aux);
            let runs = crate::x86::offers();
            invariant!(runs.rdtscp || runs.rdpid || own.tsc_aux == self.tsc_aux,
                       "TSC_AUX made {:#x} in a guest offered neither RDTSCP nor RDPID", own.tsc_aux);
            let controls = crate::x86::spec::guest_controls();
            invariant!(own.spec_ctrl & !controls.spec_ctrl == 0,
                       "IA32_SPEC_CTRL made {:#x}, bits {:#x} of it no control the CPU has", own.spec_ctrl,
                       own.spec_ctrl & !controls.spec_ctrl);
            invariant!(own.ibpbs == self.ibpbs || (own.ibpbs == self.ibpbs.wrapping_add(1) && controls.pred_cmd != 0),
                       "the IBPBs asked for went from {} to {} (the CPU's PRED_CMD {:#x})", self.ibpbs, own.ibpbs,
                       controls.pred_cmd);
            self.tsc_aux = own.tsc_aux;
            self.spec_ctrl = own.spec_ctrl;
            self.ibpbs = own.ibpbs;
            true
        }
        /// As VT-x's: CR8 to or from a register, and stepped past.
        pub fn cr8_access(&mut self, write: bool, gpr: u8) {
            let r = &mut self.regs;
            let reg = match gpr & 15 {
                1 => &mut r.rcx,
                2 => &mut r.rdx,
                3 => &mut r.rbx,
                5 => &mut r.rbp,
                6 => &mut r.rsi,
                7 => &mut r.rdi,
                8 => &mut r.r8,
                15 => &mut r.r15,
                _ => &mut r.r9,
            };
            if write {
                self.cr8 = (*reg & 0xF) as u8;
            } else {
                *reg = u64::from(self.cr8);
            }
            self.step(4);
        }
        pub fn runs_real_mode(&self) -> bool {
            true
        }
        pub fn start_at_sipi(&mut self, vector: u8) {
            self.save.cs = Segment { selector: u16::from(vector) << 8, attrib: attrib::P | attrib::S | attrib::CODE,
                                     limit: 0xFFFF, base: u64::from(vector) << 12 };
            self.save.rip = 0;
            self.save.cr0 = 0x10;
            self.save.cr4 = CR4_MCE;
            self.save.efer = 1 << 12;
            self.save.rflags = 2;
            self.save.dr6 = DR6_RESET;
            self.save.dr7 = DR7_RESET;
            self.cr4 = 0;
            self.debug_addrs = [0; 4];
        }
        pub fn init_reset(&mut self) {
            self.event = None;
            self.shadow = false;
            self.irq_window = false;
            self.nmi_window = false;
            self.nmi_masked = false;
            self.cr8 = 0;
            self.vtpr = 0;
            /* What the CPU left is the APIC's no more: INIT resets it. */
            self.stored = None;
            self.apicv_entered = false;
        }
        pub fn cr8(&self) -> u8 {
            if self.vapic { self.vtpr >> 4 } else { self.cr8 }
        }
        pub fn set_cr8(&mut self, value: u8) {
            invariant!(value < 16, "CR8 set to {:#x}", value);
            if self.vapic {
                self.vtpr = value << 4;
            } else {
                self.cr8 = value;
            }
        }

        /* VT-x's virtual APIC, as vmx.rs's `Vcpu` hands it over and the CPU
         * works it (Intel SDM vol. 3C, 30.1-30.5). */
        pub fn has_vapic(&self) -> bool {
            self.vapic
        }
        pub fn posted_capable(&self) -> bool {
            self.vapic && self.pi_capable
        }
        /// Whether an interrupt is posted for it and not taken (ON set).
        pub fn posted_waiting(&self) -> bool {
            self.posted.as_ref().is_some_and(|p| p.outstanding())
        }
        pub fn set_posted(&mut self, posted: Arc<crate::x86::vmx::PostedInterrupts>) -> bool {
            if !self.posted_capable() {
                return false;
            }
            /* Its vCPU's thread, which the run loop takes it on. */
            MY_POSTED.with(|p| *p.borrow_mut() = Some(posted.clone()));
            self.posted = Some(posted);
            true
        }
        /// The model's, as the vCPU's turn comes again in its guest: a
        /// notification it was sent there is taken by the CPU -- what was
        /// posted into VIRR -- with virtual-interrupt delivery on, and is an
        /// exit otherwise, an external interrupt's. What was posted with no
        /// notification sent there is not looked at: a CPU processes the
        /// descriptor at a notification and at nothing else.
        pub fn posted_arrival(&mut self, me: usize) -> Option<Exit> {
            let p = self.posted.as_ref()?;
            if !p.outstanding() {
                return None;
            }
            if me >= super::NOTIFY_CPUS || !super::NOTIFIED[me].swap(false, std::sync::atomic::Ordering::SeqCst) {
                return None;
            }
            if !self.apicv {
                return Some(Exit::Host);
            }
            if let Some(words) = p.take() {
                for (i, w) in words.iter().enumerate() {
                    self.virr[2 * i] |= *w as u32;
                    self.virr[2 * i + 1] |= (*w >> 32) as u32;
                }
                apicv_did("posted interrupts taken in the guest");
            }
            None
        }
        pub fn load_apic(&mut self, v: &crate::lapic::Vectors) {
            invariant!(self.vapic, "virtual-interrupt delivery asked of a CPU with no virtual APIC");
            /* What was posted is taken by the run loop before every entry
             * (nothing else runs here between that and this). */
            invariant!(self.posted.as_ref().is_none_or(|p| !p.outstanding()),
                       "an entry with interrupts posted for the CPU and not taken");
            invariant!(!self.apicv_entered,
                       "an entry with virtual-interrupt delivery on whose interrupts were never taken back");
            if let Some((irr, isr)) = self.stored.take() {
                apicv_did("entries held to what the CPU left at the exit before");
                for w in 0..8 {
                    invariant!(irr[w] & !(v.irr[w] | v.isr[w]) & if w == 0 { !0xFFFF } else { !0 } == 0,
                               "vectors {:#x} of word {} the CPU left requested are neither requested nor in service at the next entry",
                               irr[w] & !(v.irr[w] | v.isr[w]), w);
                    invariant!(isr[w] & !v.isr[w] & if w == 0 { !0xFFFF } else { !0 } == 0,
                               "vectors {:#x} of word {} the CPU left in service are not at the next entry",
                               isr[w] & !v.isr[w], w);
                }
            }
            self.virr = v.irr;
            self.visr = v.isr;
            self.vtpr = v.tpr;
            self.eoi_exit = v.eoi_exit();
            self.apicv = true;
        }
        pub fn apicv_off(&mut self) {
            invariant!(!self.apicv_entered,
                       "an entry with virtual-interrupt delivery on whose interrupts were never taken back");
            self.apicv = false;
            self.stored = None;
        }
        pub fn take_apic(&mut self) -> ([u32; 8], [u32; 8], u8) {
            self.apicv_entered = false;
            self.stored = Some((self.virr, self.visr));
            (self.virr, self.visr, self.vtpr)
        }
        /// The guest's CPU entered: an entry that hands back what the CPU did.
        pub fn entered(&mut self) {
            invariant!(!self.vapic || self.apicv || self.vtpr >> 4 >= self.tpr_window,
                       "VM-entry with TPR threshold {} above VTPR class {}", self.tpr_window, self.vtpr >> 4);
            if self.apicv {
                self.apicv_entered = true;
            }
        }
        /// Whether the guest's writes of x2APIC register `msr` are the CPU's
        /// to perform: TPR, EOI and SELF_IPI, under virtual-interrupt
        /// delivery.
        pub fn virtualizes(&self, msr: u32) -> bool {
            self.apicv && matches!(msr, 0x808 | 0x80B | 0x83F)
        }
        /// The guest's write of `value` to `msr`, which the CPU performs
        /// (`virtualizes`): nothing for one it faults -- a #GP the guest
        /// takes itself -- and an EOI-induced exit for an EOI of a vector the
        /// bitmap names.
        pub fn virtual_wrmsr(&mut self, msr: u32, value: u64) -> Option<Exit> {
            match msr {
                0x808 if value >> 8 == 0 => {
                    apicv_did("TPR writes performed");
                    self.vtpr = value as u8;
                }
                0x80B if value == 0 => {
                    let vector = highest8(&self.visr)?;
                    self.visr[usize::from(vector / 32)] &= !(1 << (vector % 32));
                    if self.eoi_exit[usize::from(vector / 64)] & (1 << (vector % 64)) != 0 {
                        apicv_did("EOIs performed and exited after, level-triggered");
                        return Some(Exit::Eoi { vector });
                    }
                    apicv_did("EOIs performed");
                }
                0x83F if value >> 8 == 0 => {
                    apicv_did("self-IPIs performed");
                    self.virr[usize::from(value as u8 / 32)] |= 1 << (value as u8 % 32);
                }
                _ => apicv_did("writes faulted"),
            }
            None
        }
        /// A `mov` to CR8 the CPU performed, under the TPR shadow.
        pub fn virtual_cr8(&mut self, value: u8) {
            apicv_did("CR8 writes performed");
            self.vtpr = (value & 0xF) << 4;
        }
        /// What virtual-interrupt delivery hands the guest now, if anything:
        /// the highest vector requested, when its class is above the
        /// processor priority's, the guest takes interrupts and no
        /// interrupt window is asked for -- whose exit comes first.
        fn virtual_pending(&self) -> Option<u8> {
            if !self.apicv || self.irq_window || self.save.rflags & RFLAGS_IF == 0 || self.shadow || self.event.is_some() {
                return None;
            }
            let rvi = highest8(&self.virr)?;
            let svi = highest8(&self.visr).unwrap_or(0);
            let ppr = if self.vtpr >> 4 >= svi >> 4 { self.vtpr } else { svi & 0xF0 };
            (rvi >> 4 > ppr >> 4).then_some(rvi)
        }
        pub fn cr0_write(&mut self, value: u64) {
            self.save.cr0 = value;
            self.step(3);
        }
        pub fn interruptible(&self) -> bool {
            self.save.rflags & RFLAGS_IF != 0 && !self.shadow && self.event.is_none()
        }
        pub fn nmi_allowed(&self) -> bool {
            !self.nmi_masked && !self.shadow && self.event.is_none()
        }
        pub fn event_queued(&self) -> bool {
            self.event.is_some()
        }
        /// Queue `e`, which the loop may only do when nothing else is on its
        /// way in: what was would be lost.
        fn queue(&mut self, e: Event) {
            invariant!(self.event.is_none(), "{:?} injected over {:?}, which is lost", e, self.event);
            self.event = Some(e);
        }
        pub fn inject_extint(&mut self, vector: u8) {
            invariant!(self.save.rflags & RFLAGS_IF != 0 && !self.shadow,
                       "interrupt {:#x} injected into a guest that cannot take one", vector);
            self.queue(Event::Interrupt(vector));
        }
        pub fn inject_nmi(&mut self) {
            invariant!(!self.nmi_masked && !self.shadow, "an NMI injected into a guest that cannot take one");
            self.queue(Event::Nmi);
            self.nmi_masked = true;
        }
        pub fn request_nmi_window(&mut self) {
            self.nmi_window = true;
        }
        pub fn inject_ud(&mut self) {
            self.queue(Event::Exception(6));
        }
        pub fn inject_gp(&mut self) {
            self.queue(Event::Exception(13));
        }
        pub fn reflect_exception(&mut self, vector: u8, _error: Option<u32>) {
            invariant!(vector == 1 || vector == 17, "exception {} given back to the guest", vector);
            invariant!(!(vector == 17 && self.split_lock),
                "a split lock given back to the guest as an #AC it never asked for");
            self.queue(Event::Exception(vector));
        }
        pub fn skip_icebp(&mut self) {
            self.step(1);
        }
        /// The host's split lock detection raised the last exit's #AC, as
        /// the script says (VT-x alone): the run loop steps it, never gives
        /// it back.
        pub fn split_lock_ac(&self) -> bool {
            self.split_lock
        }
        pub fn step_split_lock(&mut self) {
            invariant!(self.vmx && self.split_lock, "a step past a split lock there was none of");
            self.split_lock = false;
            self.stepping = true;
        }
        pub fn request_irq_window(&mut self) {
            self.irq_window = true;
        }
        pub fn clear_irq_window(&mut self) {
            self.irq_window = false;
            self.tpr_window = 0;
        }
        /// As the backends': an exit when the guest's task priority drops
        /// below `class` -- the TPR threshold under VT-x's TPR shadow,
        /// AMD-V's V_IRQ at that priority.
        pub fn request_tpr_window(&mut self, class: u8) {
            self.tpr_window = class & 0xF;
        }
        /// Whether a write of CR8 the CPU performed itself just dropped the
        /// task priority below the class a window was asked for: the exit
        /// the backends have the CPU make there.
        pub fn tpr_window_hit(&mut self) -> bool {
            let hit = self.tpr_window != 0 && !self.apicv && self.vtpr >> 4 < self.tpr_window;
            if hit {
                apicv_did("a task priority lowered below an interrupt it held");
            }
            hit
        }
        pub fn dump(&self, out: &mut dyn core::fmt::Write) -> core::fmt::Result {
            write!(out, "rip {:#x} rflags {:#x} event {:?}", self.save.rip, self.save.rflags, self.event)
        }
        pub fn read_whole_state(&mut self) -> bool {
            true
        }

        pub fn flush_tlb(&mut self) {
            self.flushes += 1;
        }

        /// The guest entered: what was queued for it, taken -- the one way
        /// an event leaves the queue, but for INIT's reset -- or, with none,
        /// what virtual-interrupt delivery hands it.
        pub fn take_event(&mut self) {
            if let Some(e) = self.event.take() {
                self.taken.push(e);
                self.shadow = false;
                if e == Event::Nmi {
                    self.nmi_window = false;
                }
            } else if let Some(vector) = self.virtual_pending() {
                self.virr[usize::from(vector / 32)] &= !(1 << (vector % 32));
                self.visr[usize::from(vector / 32)] |= 1 << (vector % 32);
                self.taken.push(Event::Interrupt(vector));
                apicv_did("interrupts delivered");
            }
        }
    }

    /// The highest vector set in eight words of a bit each.
    fn highest8(words: &[u32; 8]) -> Option<u8> {
        (0..8).rev().find(|&w| words[w] != 0).map(|w| (w as u32 * 32 + 31 - words[w].leading_zeros()) as u8)
    }

    /// What a guest does at an entry of one of its CPUs.
    pub enum Next {
        /// This exit, having done what it did to its registers and memory.
        Exit(Exit),
        /// Another of its CPUs runs first, this one in its guest meanwhile.
        Switch(usize),
    }

    /// What a guest is here: asked, at each entry of CPU `cpu`, what it does
    /// next -- the event queued for it taken (`Backend::take_event`), unless
    /// the guest's model is of an entry that did not happen or of a fault on
    /// the event's way in; None when it has nothing more to do.
    pub trait Guest: Send {
        fn next(&mut self, cpu: usize, v: &mut Backend, memory: &GuestMemory) -> Option<Next>;
    }

    static GUEST: Mutex<Option<Box<dyn Guest>>> = Mutex::new(None);

    /// The guest that CPUs entered from here on run, until the next is set.
    pub fn set_guest(g: Option<Box<dyn Guest>>) {
        *GUEST.lock().unwrap_or_else(|e| e.into_inner()) = g;
    }

    /* A guest of several CPUs runs each on a thread of its own, as the
     * kernel runs each on a task -- one at a time, the one with the turn: so
     * a run is the same every time, and the order the CPUs run in is decided
     * here and by the script, where a CPU leaves the host. A CPU that enters
     * its guest may be told another runs first (`Next::Switch`); one that
     * waits to be woken hands the turn on as a host would: to a CPU that can
     * run -- in its guest, or rung -- and when none can, to the sleeper due
     * first, the clock jumped to when it is due. Nothing passes the turn
     * round a ring of sleepers, and a wake-up is the one thread's it is for. */
    #[derive(Clone)]
    enum Turn {
        /// Has the turn.
        Running,
        /// In its guest, or not started: runs when handed the turn.
        Ready,
        /// Waiting to be woken -- rung, or at `until`.
        Asleep { until: u64, rung: Arc<AtomicBool> },
        Done,
    }

    struct Baton {
        cpus: Vec<Turn>,
        threads: Vec<Option<std::thread::Thread>>,
        holder: usize,
        /// A thread panicked: the rest leave their runs, for it to be reported.
        abort: bool,
    }

    impl Baton {
        /// Who runs after `me`, which is waiting (Ready or Asleep) or done: a
        /// CPU that can run -- the first after `me` round the ring, `me`
        /// last -- or else the sleeper due first, the clock moved on to when
        /// it is; None when every CPU is done.
        fn pick(&self, me: usize) -> Option<(usize, u64)> {
            let n = self.cpus.len();
            let order = (1..=n).map(|k| (me + k) % n);
            let runnable = |t: &Turn| match t {
                Turn::Ready => true,
                Turn::Asleep { rung, .. } => rung.load(Ordering::Relaxed),
                _ => false,
            };
            if let Some(i) = order.clone().find(|&i| runnable(&self.cpus[i])) {
                return Some((i, 0));
            }
            order.filter_map(|i| match &self.cpus[i] {
                Turn::Asleep { until, .. } => Some((i, *until)),
                _ => None,
            }).min_by_key(|&(_, until)| until)
        }
    }

    static BATON: Mutex<Option<Baton>> = Mutex::new(None);
    /// Turns handed from one thread to another, for `HV_FUZZ_STATS`.
    pub static HANDOFFS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    pub static SLEEPS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

    /// Entries the host CPU's timer, armed for a guest's timer edge, took
    /// the guest out of (`timer_at`), for `HV_FUZZ_STATS`.
    pub static TIMER_EXITS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

    /// The host CPU's timer, as `kcore::cpu::timer_at` arms it: the deadline
    /// it is armed for, sooner ones winning; spent when it fires.
    pub fn arm_timer(deadline_ns: u64) {
        if deadline_ns > crate::time::peek() {
            ARMED.with(|a| a.set(a.get().min(deadline_ns)));
        }
    }

    /// The host's tick, as `Cpu::local_timer_fired` re-arms the timer for
    /// the next of them: what one that lands between the loop's round and
    /// the entry does to an arming the round made (`vm::Cpu::enter`).
    const HOST_TICK_NS: u64 = 10_000_000;

    thread_local! {
        static ARMED: Cell<u64> = const { Cell::new(u64::MAX) };
        static LAST_TICK: Cell<u64> = const { Cell::new(0) };
        static VCPU: Cell<usize> = const { Cell::new(0) };
        /// The descriptor this thread's vCPU takes its posted interrupts
        /// from (`Backend::set_posted`).
        static MY_POSTED: std::cell::RefCell<Option<Arc<crate::x86::vmx::PostedInterrupts>>> =
            const { std::cell::RefCell::new(None) };
    }

    /// A vCPU's task about to wait: what was posted for it is taken by its
    /// loop before it looks at anything -- and here, where nothing runs but
    /// it between that look and this wait, nothing more can have come.
    pub fn check_nothing_posted() {
        MY_POSTED.with(|p| {
            if let Some(p) = p.borrow().as_ref() {
                invariant!(!p.outstanding(), "a CPU waits with an interrupt posted for it and not taken");
            }
        });
    }

    fn baton() -> std::sync::MutexGuard<'static, Option<Baton>> {
        BATON.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// This thread runs CPU `i`: and, with the CPUs on threads, it is the
    /// thread a turn for `i` wakes.
    pub fn set_vcpu(i: usize) {
        VCPU.with(|v| v.set(i));
        MY_POSTED.with(|p| *p.borrow_mut() = None);
        if let Some(b) = baton().as_mut() {
            if let Some(t) = b.threads.get_mut(i) {
                *t = Some(std::thread::current());
            }
        }
    }

    /// `n` CPUs on threads of their own from here, the first to run first.
    pub fn begin_threads(n: usize) {
        let mut cpus = vec![Turn::Ready; n];
        cpus[0] = Turn::Running;
        *baton() = Some(Baton { cpus, threads: vec![None; n], holder: 0, abort: false });
    }

    pub fn end_threads() {
        *baton() = None;
    }

    /// Whether the CPUs are on threads of their own.
    pub fn threaded() -> bool {
        baton().is_some()
    }

    /// Wait for CPU `me`'s turn.
    pub fn wait_turn(me: usize) {
        loop {
            {
                let mut b = baton();
                match b.as_mut() {
                    None => return,
                    Some(b) if b.abort => panic!("aborted: another CPU's thread panicked"),
                    Some(b) if b.holder == me => {
                        b.cpus[me] = Turn::Running;
                        return;
                    }
                    Some(_) => {}
                }
            }
            /* An unpark before the park is kept: no turn is missed. */
            std::thread::park();
        }
    }

    /// The turn from `me`, now `state`, to whoever runs next -- `me` itself
    /// when it is the one: true when it is.
    fn hand_on(me: usize, state: Turn) -> bool {
        let mut b = baton();
        let Some(bt) = b.as_mut() else { return true };
        bt.cpus[me] = state;
        let Some((next, due)) = bt.pick(me) else { return true };
        crate::time::reach(due);
        if next == me {
            bt.cpus[me] = Turn::Running;
            return true;
        }
        bt.holder = next;
        let thread = bt.threads[next].clone();
        drop(b);
        HANDOFFS.fetch_add(1, Ordering::Relaxed);
        if let Some(t) = thread {
            t.unpark();
        }
        false
    }

    /// CPU `me` waits to be woken -- by `rung`, or at `until`: the turn goes
    /// on, and this returns when it is this CPU's again.
    pub fn sleep_until(until: u64, rung: &Arc<AtomicBool>) {
        SLEEPS.fetch_add(1, Ordering::Relaxed);
        let me = VCPU.with(|v| v.get());
        if !hand_on(me, Turn::Asleep { until, rung: rung.clone() }) {
            wait_turn(me);
        }
    }

    /// The CPU after `me`, with the CPUs on threads: who a HLT waited out
    /// in the world switch lets run meanwhile (`enter_script`), as another
    /// CPU of a host's runs while one spins.
    fn next_cpu(me: usize) -> Option<usize> {
        let b = baton();
        let n = b.as_ref()?.cpus.len();
        (n > 1).then(|| (me + 1) % n)
    }

    /// CPU `me`, in its guest, lets `to` run first -- if `to` can run.
    fn switch_to(me: usize, to: usize) {
        {
            let mut b = baton();
            let Some(bt) = b.as_mut() else { return };
            let can = match bt.cpus.get(to) {
                Some(Turn::Ready) => true,
                Some(Turn::Asleep { until, rung }) => rung.load(Ordering::Relaxed) || *until <= crate::time::peek(),
                _ => false,
            };
            if to == me || !can {
                return;
            }
            bt.cpus[me] = Turn::Ready;
            bt.holder = to;
            let thread = bt.threads[to].clone();
            drop(b);
            HANDOFFS.fetch_add(1, Ordering::Relaxed);
            if let Some(t) = thread {
                t.unpark();
            }
        }
        wait_turn(me);
    }

    /// CPU `me`'s thread is done: the next has its turn.
    pub fn finished(me: usize) {
        hand_on(me, Turn::Done);
    }

    /// A thread panicked: every other leaves its run.
    pub fn abort() {
        let threads = match baton().as_mut() {
            Some(b) => {
                b.abort = true;
                b.threads.clone()
            }
            None => Vec::new(),
        };
        for t in threads.into_iter().flatten() {
            t.unpark();
        }
    }

    pub struct Cpu {
        backend: Backend,
        /// Its number in its guest, and its last entry as the clock saw it:
        /// what vm.rs's records an exit with.
        index: u32,
        last_run: crate::x86::svm::Run,
        /// The pid its records say its task by, as vm.rs's keeps it.
        pid: u32,
    }

    impl Cpu {
        pub fn new(machine: &Machine, _memory: &GuestMemory, _exceptions: u32, index: u32) -> crate::Result<Cpu> {
            let mut backend = Backend::new();
            backend.vmx = machine.caps().vendor() == crate::Vendor::Vmx;
            backend.vapic = backend.vmx && machine.vapic;
            backend.pi_capable = backend.vapic && machine.posted;
            Ok(Cpu { backend, index, last_run: Default::default(), pid: crate::trace::pid() })
        }
        pub fn note_task(&mut self) {
            self.pid = crate::trace::pid();
        }
        pub fn pid(&self) -> u32 {
            self.pid
        }
        pub fn backend(&self) -> &Backend {
            &self.backend
        }
        pub fn backend_mut(&mut self) -> &mut Backend {
            &mut self.backend
        }

        /// Into the guest, which does what its script says -- to the end of
        /// which it shuts down -- letting the others run first when it says
        /// so. Its exit recorded as vm.rs's `Cpu::enter` records one, with
        /// the event on: the record built from whatever the script left in
        /// the registers.
        pub fn enter(&mut self, memory: &GuestMemory, _machine: &Machine, kick: Option<&Kick>,
                     fast: Option<&mut dyn crate::x86::fast::FastExit>)
            -> core::result::Result<(Exit, u32), Refusal>
        {
            let entered = self.enter_script(memory, kick, fast);
            if crate::trace::on::<crate::trace::HvExit>() {
                if let Ok((exit, _)) = &entered {
                    let b = &self.backend;
                    let regs = crate::tp::ExitRegs { rip: b.save().rip, rax: b.save().rax, rcx: b.regs().rcx };
                    crate::tp::exit(self.index, self.pid, exit, regs, self.last_run, None);
                }
            }
            entered
        }

        fn enter_script(&mut self, memory: &GuestMemory, kick: Option<&Kick>,
                        mut fast: Option<&mut dyn crate::x86::fast::FastExit>)
            -> core::result::Result<(Exit, u32), Refusal>
        {
            let me = VCPU.with(|v| v.get());
            invariant!(crate::sync::held() == 0, "CPU {} enters its guest with {} of the kernel's locks held", me,
                       crate::sync::held());
            /* The host's tick, where one came since the last entry: its
             * interrupt, taken on the way in, re-arms the timer for the next
             * tick whatever it was armed for -- an arming of the guest's edge
             * made in the loop's round among it. */
            let now = crate::time::peek();
            if now / HOST_TICK_NS != LAST_TICK.with(|t| t.get()) / HOST_TICK_NS {
                LAST_TICK.with(|t| t.set(now));
                ARMED.with(|a| a.set((now / HOST_TICK_NS + 1) * HOST_TICK_NS));
            }
            /* Now and then another CPU runs first: the time between the
             * round's last look and the entry, the host's interrupts still
             * on -- where what is posted for this CPU finds it on its way in
             * and not yet in. */
            if !crate::cpu::fast_turn(self.backend.save().rip, crate::time::peek()) {
                if let Some(to) = next_cpu(me) {
                    switch_to(me, to);
                }
            }
            if let Some(k) = kick {
                if !k.entering(me as u32) {
                    k.left();
                    return Ok((Exit::Kicked, me as u32));
                }
                let armed = ARMED.with(|a| a.get());
                invariant!(k.edge().is_none_or(|edge| armed <= edge),
                           "CPU {} enters its guest with the host's timer armed for {} ns, past the edge {:?} ns its \
                            loop asked for", me, armed, k.edge());
            }
            crate::cpu::in_guest(me, true);
            self.backend.entered();
            let mut entered_at = crate::time::cycle_counter();
            let exit = loop {
                crate::time::progressed();
                /* A notification of what other CPUs posted while it ran. */
                if let Some(exit) = self.backend.posted_arrival(me) {
                    break exit;
                }
                /* A kick that reached it here: the exit it is for. */
                if crate::cpu::KICKED.get(me).is_some_and(|k| k.swap(false, std::sync::atomic::Ordering::SeqCst)) {
                    break Exit::Host;
                }
                /* What another CPU posted for it is delivered by a
                 * notification taken here, or by a kick that ends the guest's
                 * turn and has its loop take it: posted with neither on its
                 * way, it waits for an exit of some other kind -- the host's
                 * tick. A notification sent while the vCPU was on its way in
                 * with the host's interrupts on was ended by the host. */
                invariant!(!self.backend.posted_waiting()
                           || crate::cpu::NOTIFIED.get(me).is_some_and(|n| n.load(std::sync::atomic::Ordering::SeqCst)),
                           "CPU {} runs its guest with an interrupt posted for it, and neither a notification nor a \
                            kick on its way to deliver it", me);
                /* The host CPU's timer, armed for the guest's timer edge, at
                 * it: a host interrupt, and the edge goes in after it. */
                if ARMED.with(|a| a.get()) <= crate::time::peek() {
                    ARMED.with(|a| a.set(u64::MAX));
                    TIMER_EXITS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    break Exit::Host;
                }
                let next = GUEST.lock().unwrap_or_else(|e| e.into_inner()).as_mut()
                    .and_then(|g| g.next(me, &mut self.backend, memory));
                match next {
                    None => break Exit::Shutdown,
                    /* A WRMSR, three in four of them offered to the world
                     * switch's own loop as the backends offer every one
                     * (`hvarch::x86::fast`) -- answered there, the guest goes
                     * on past it, entered again as the entry above entered
                     * it; the rest go the loop's way, as a refusal does. */
                    Some(Next::Exit(Exit::Msr { write: true })) if fast.is_some() => {
                        let (msr, value, rip) = {
                            let b = &self.backend;
                            (b.regs().rcx as u32, ((b.regs().rdx & 0xFFFF_FFFF) << 32) | (b.save().rax & 0xFFFF_FFFF),
                             b.save().rip)
                        };
                        if !crate::cpu::fast_turn(value, rip) {
                            break Exit::Msr { write: true };
                        }
                        let mut ran = self.last_run;
                        ran.next(crate::trace::on::<crate::trace::HvExit>(), entered_at, crate::time::cycle_counter());
                        if !fast.as_deref_mut().is_some_and(|f| f.wrmsr(msr, value, rip, ran)) {
                            break Exit::Msr { write: true };
                        }
                        self.last_run = ran;
                        self.backend.skip_msr();
                        crate::cpu::FAST_ANSWERED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        invariant!(crate::sync::held() == 0, "CPU {} answered a WRMSR in the world switch with {} of the \
                                   kernel's locks held", me, crate::sync::held());
                        if let Some(k) = kick {
                            if !k.entering(me as u32) {
                                crate::cpu::in_guest(me, false);
                                return Ok((Exit::Kicked, me as u32));
                            }
                            let armed = ARMED.with(|a| a.get());
                            invariant!(k.edge().is_none_or(|edge| armed <= edge),
                                       "CPU {} entered its guest again past a WRMSR with the host's timer armed for {} \
                                        ns, past the edge {:?} ns", me, armed, k.edge());
                        }
                        self.backend.entered();
                        entered_at = crate::time::cycle_counter();
                    }
                    /* A HLT with interrupts on, nothing waiting in the virtual
                     * APIC, posted interrupts in use and no window asked
                     * for -- as vmx.rs's loop offers one (`FastExit::hlt`):
                     * ended there by what is posted meanwhile, the guest
                     * entered again past it; else the loop's halt. Here the
                     * other CPUs wait their turn meanwhile, so it is ended
                     * by what was posted before it, or not at all. */
                    Some(Next::Exit(Exit::Hlt)) if fast.is_some() && {
                        crate::cpu::HLTS_MADE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        self.backend.fast_hlt_offered()
                    } => {
                        crate::cpu::HLTS_OFFERED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        let rip = self.backend.save().rip;
                        /* Now and then another CPU runs first -- and may post
                         * for this one, which the wait then ends for. */
                        if crate::cpu::fast_turn(rip, entered_at) {
                            if let Some(to) = next_cpu(me) {
                                switch_to(me, to);
                            }
                        }
                        let mut ran = self.last_run;
                        ran.next(crate::trace::on::<crate::trace::HvExit>(), entered_at, crate::time::cycle_counter());
                        if !fast.as_deref_mut().is_some_and(|f| f.hlt(rip, ran)) {
                            break Exit::Hlt;
                        }
                        self.last_run = ran;
                        self.backend.skip_hlt();
                        crate::cpu::FAST_HLTS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        invariant!(crate::sync::held() == 0, "CPU {} ended a HLT in the world switch with {} of the \
                                   kernel's locks held", me, crate::sync::held());
                        if let Some(k) = kick {
                            if !k.entering(me as u32) {
                                crate::cpu::in_guest(me, false);
                                return Ok((Exit::Kicked, me as u32));
                            }
                        }
                        self.backend.entered();
                        entered_at = crate::time::cycle_counter();
                    }
                    Some(Next::Exit(exit)) => break exit,
                    Some(Next::Switch(to)) => switch_to(me, to),
                }
            };
            let timed = crate::trace::on::<crate::trace::HvExit>();
            self.last_run.next(timed, entered_at, crate::time::cycle_counter());
            crate::cpu::in_guest(me, false);
            if let Some(k) = kick {
                k.left();
            }
            Ok((exit, me as u32))
        }
    }
}
