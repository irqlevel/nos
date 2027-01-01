//! The CPUID and MSR policy (`hypervisor/hv/src/policy.rs`) held to a model of its
//! own, for a host CPU made up an input (`cpu::set_host`):
//!
//! - every leaf a guest can ask -- of the basic range, the extended one and
//!   the hypervisor's -- answered with no more of the host's than the model
//!   lets through, and a leaf the model does not name, or one past the top
//!   the guest is told, with nothing at all;
//! - every feature an answer offers backed by what it promises: the MSR it
//!   names answered, the bit of EFER it names taken (`IMPLIED`) -- what
//!   would have caught IBPB offered with nothing behind PRED_CMD, and Zen
//!   4's AutoIBRS offered with the EFER bit that turns it on refused;
//! - every MSR the model does not name refused both ways, a #GP, and every
//!   one it names answered as it says (`MSRS`).
//!
//! The model is written from the manuals, not from the policy: a bit or an
//! MSR the policy comes to offer is a finding here until the model is told
//! of it too, on purpose.
//!
//! XSAVE's state is offered as far as the host switches it (`fp::offered`,
//! made up with the host): leaf 1's XSAVE line and leaf 0xD answered for
//! what is offered, and for the asking CPU's own CR4 and XCR0, which the
//! input makes up too. RDTSCP, RDPID and INVPCID as far as they run in a
//! guest (`x86::offers`, made up with the host too), and TSC_AUX with the
//! first two. The speculation controls as far as the host has them, and
//! IA32_SPEC_CTRL and IA32_PRED_CMD as what the guest's CPUID promises of
//! them: the bits its answers name, and nothing else.
//!
//! Where the guest's CPUs sit is a made-up host's threads given to a
//! made-up guest (`place::Shape`), and every topology leaf -- leaf 1's
//! counts, leaf 4's and AMD's 0x8000_001D's sharing, the x2APIC topology
//! leaf, AMD's 0x8000_0008 and 0x8000_001E -- held to what the manuals say
//! a package of that shape answers: one package, APIC IDs the CPUs'
//! numbers, a core's threads in its low bit where it has two.
//!
//! The hypervisor's range is KVM's by default, as its ABI has it
//! (Documentation/virt/kvm/x86/cpuid.rst): the signature, and of the
//! features NOP_IO_DELAY and, with APICs, PV_EOI -- nothing else, and
//! nothing past 0x4000_0001. A firmware guest that asks for Hyper-V gets
//! Microsoft's vendor, Hv#1 and only the hypercall with XMM fast input,
//! VP-index, time, frequency, virtual-APIC, SynIC and direct-synthetic-timer facilities implemented behind
//! it, plus the remote-flush and cluster-IPI recommendations. APIC access is
//! recommended without APIC virtualization, and AutoEOI is deprecated with it;
//! nothing past 0x4000_0005.

use crate::place::{Shape, Topology};
use crate::policy::{self, model_answers, model_differs, model_digest, Asker, Cpuid, Own, MSR_ANSWER};
use crate::targets::Input;
use crate::x86::{self, cpu, fp};
use crate::x86::svm::vmcb::Save;

/* The tops of the two ranges a guest may be told: the highest leaf the
 * model answers in each. */
const BASIC_TOP: u32 = 0x16;
const EXT_TOP: u32 = 0x8000_0021;

/* Leaf 1 ECX: SSE3, PCLMULQDQ, SSSE3, CMPXCHG16B, SSE4.1, SSE4.2, MOVBE,
 * POPCNT, AES-NI, RDRAND -- instructions that run on the CPU as they are,
 * on registers the FXSAVE area holds -- and PCID, tags in the guest's own
 * TLB entries. x2APIC for a guest with APICs, and the hypervisor bit, are
 * the policy's own. */
const LEAF1_ECX: u32 = (1 << 0) | (1 << 1) | (1 << 9) | (1 << 13) | (1 << 17) | (1 << 19) | (1 << 20) | (1 << 22)
    | (1 << 23) | (1 << 25) | (1 << 30);
const LEAF1_ECX_X2APIC: u32 = 1 << 21;
const LEAF1_ECX_HYPERVISOR: u32 = 1 << 31;
/* Leaf 1 ECX: the APIC timer's TSC-deadline mode, for a guest with APICs
 * (the stand-in's TSC rate is known). EDX: HTT, where a package has room
 * for more than one APIC ID. */
const LEAF1_ECX_TSC_DEADLINE: u32 = 1 << 24;
const LEAF1_EDX_HTT: u32 = 1 << 28;
/* 0x8000_0001 ECX: TOPOEXT, AMD's topology leaves, as the host has it. */
const EXT1_ECX_TOPOEXT: u32 = 1 << 22;
/* Leaf 1 ECX's XSAVE line: XSAVE where any of its state is offered, and
 * OSXSAVE as the asking CPU's CR4 has it; AVX where AVX's is, and FMA and
 * F16C with it as the host has them -- VEX-coded on the YMM registers. */
const LEAF1_ECX_XSAVE: u32 = 1 << 26;
const LEAF1_ECX_OSXSAVE: u32 = 1 << 27;
const LEAF1_ECX_AVX: u32 = 1 << 28;
const LEAF1_ECX_AVX_LINE: u32 = (1 << 12) | (1 << 29);
const CR4_OSXSAVE: u64 = 1 << 18;
/* Leaf 1 EDX: FPU, VME, DE, PSE, TSC, MSR, PAE, MCE, CX8, SEP, MTRR, PGE,
 * MCA, CMOV, PAT, PSE-36, CLFLUSH, MMX, FXSR, SSE, SSE2. The APIC is the
 * policy's own, for a guest with APICs. */
const LEAF1_EDX: u32 = 0x1F | (1 << 5) | (1 << 6) | (1 << 7) | (1 << 8) | (1 << 11) | (1 << 12) | (1 << 13)
    | (1 << 14) | (1 << 15) | (1 << 16) | (1 << 17) | (1 << 19) | (1 << 23) | (1 << 24) | (1 << 25) | (1 << 26);
const LEAF1_EDX_APIC: u32 = 1 << 9;
/* Leaf 6 EAX: ARAT, for a guest with APICs. */
const LEAF6_EAX_ARAT: u32 = 1 << 2;
/* 0x8000_0001 ECX: LAHF in long mode, LZCNT, SSE4A, misaligned SSE,
 * PREFETCHW. */
const EXT1_ECX: u32 = (1 << 0) | (1 << 5) | (1 << 6) | (1 << 7) | (1 << 8);
/* 0x8000_0001 EDX: leaf 1's mirrors (FPU to CX8, MTRR to PSE-36, MMX,
 * FXSR), SYSCALL, NX, the MMX extensions, 1 GiB pages, long mode; and
 * RDTSCP where it runs in a guest. */
const EXT1_EDX: u32 = 0x1FF | (1 << 11) | (0x3F << 12) | (1 << 20) | (1 << 22) | (1 << 23) | (1 << 24) | (1 << 26)
    | (1 << 29);
const EXT1_EDX_RDTSCP: u32 = 1 << 27;
/* 0x8000_0007 EDX: the invariant TSC. */
const EXT7_EDX: u32 = 1 << 8;
/* 0x8000_0008 EAX: the physical and linear address widths -- the second
 * 48 at most, LA57 not being offered. EBX: CLZERO,
 * the FP error pointers always saved, and two the CPU is not affected by
 * -- speculative store bypass, branch type confusion. */
const EXT8_EBX: u32 = (1 << 0) | (1 << 2) | (1 << 26) | (1 << 29);
/* 0x8000_0021 EAX: no nested data breakpoints, LFENCE serializing, VERW
 * clearing what TSA leaves, a null selector clearing the base, and not
 * affected by SRSO, at all or across user and kernel. ECX: not affected
 * by TSA-SQ or TSA-L1. */
const EXT21_EAX: u32 = (1 << 0) | (1 << 2) | (1 << 5) | (1 << 6) | (1 << 29) | (1 << 30);
/* The speculation controls, as far as the host has them: leaf 7's EDX --
 * IBRS and IBPB, STIBP, SSBD; its subleaf 2's -- PSFD, IPRED_CTRL,
 * RRSBA_CTRL, DDPD_U, BHI_CTRL, and MCDT_NO, a fact; 0x8000_0008's EBX --
 * IBPB, IBRS, STIBP, SSBD, PSFD, and IBPB_RET, a fact of that IBPB; and
 * 0x8000_0021's EAX -- SBPB, and IBPB_BRTYPE, a fact of IBPB. What each
 * promises of IA32_SPEC_CTRL and IA32_PRED_CMD is `promised`'s. */
const LEAF7_EDX_SPEC: u32 = (1 << 26) | (1 << 27) | (1 << 31);
const LEAF7_2_EDX: u32 = 0x3F;
const EXT8_EBX_SPEC: u32 = (1 << 12) | (1 << 14) | (1 << 15) | (1 << 24) | (1 << 28) | (1 << 30);
const EXT21_EAX_SPEC: u32 = (1 << 27) | (1 << 28);
const EXT21_ECX: u32 = (1 << 1) | (1 << 2);

/* Leaf 7, subleaf 0: FSGSBASE, BMI1, the x87 FDP and CS/DS facts, SMEP,
 * BMI2, ERMS, RDSEED, ADX, SMAP, CLFLUSHOPT, CLWB and SHA in EBX; UMIP and
 * GFNI in ECX; FSRM, MD_CLEAR, SERIALIZE and ARCH_CAPABILITIES in EDX --
 * what runs as it is, on no state the host would switch, and facts of the
 * CPU. */
const LEAF7_EBX: u32 = (1 << 0) | (1 << 3) | (1 << 6) | (1 << 7) | (1 << 8) | (1 << 9) | (1 << 13) | (1 << 18)
    | (1 << 19) | (1 << 20) | (1 << 23) | (1 << 24) | (1 << 29);
const LEAF7_ECX: u32 = (1 << 2) | (1 << 8);
const LEAF7_EDX: u32 = (1 << 4) | (1 << 10) | (1 << 14) | (1 << 29);
/* And where AVX's state is offered, its line: AVX2 in EBX, VAES and
 * VPCLMULQDQ in ECX. Where each runs in a guest, INVPCID in EBX and RDPID
 * in ECX. */
const LEAF7_EBX_AVX: u32 = 1 << 5;
const LEAF7_ECX_AVX: u32 = (1 << 9) | (1 << 10);
const LEAF7_EBX_INVPCID: u32 = 1 << 10;
const LEAF7_ECX_RDPID: u32 = 1 << 22;
/* And where PKRU is switched, PKU, and OSPKE as the asking CPU's CR4.PKE
 * has it. */
const LEAF7_ECX_PKU: u32 = 1 << 3;
const LEAF7_ECX_OSPKE: u32 = 1 << 4;
const CR4_PKE: u64 = 1 << 22;
/* Subleaf 1, the last answered (subleaf 0's EAX no more than 1): in EAX the
 * fast string facts -- zero-length MOVSB, short STOSB, short CMPSB and SCASB
 * -- and where AVX's state is offered the VEX-coded SHA512, SM3, SM4,
 * AVX-VNNI and AVX-IFMA; in EDX AVX-VNNI-INT8, AVX-NE-CONVERT and
 * AVX-VNNI-INT16; nothing in EBX or ECX. */
const LEAF7_LAST: u32 = 2;
const LEAF7_1_EAX: u32 = (1 << 10) | (1 << 11) | (1 << 12);
const LEAF7_1_EAX_AVX: u32 = (1 << 0) | (1 << 1) | (1 << 2) | (1 << 4) | (1 << 23);
const LEAF7_1_EDX_AVX: u32 = (1 << 4) | (1 << 5) | (1 << 10);

/* Leaf 0xD (SDM vol. 1, 13.2; APM vol. 2, 11.5.2): XSAVE's standard area
 * is the legacy region and the header, 576 bytes, then each component at
 * its offset -- AVX's at 576, 256 bytes long, unaligned in the compacted
 * one too. Subleaf 1 EAX: XSAVEOPT, XSAVEC and XGETBV's ECX 1 may be the
 * host's; XSAVES, whose supervisor state nothing switches, and XFD not. */
const XSAVE_LEGACY: u32 = 576;
const XSAVE_AVX_OFFSET: u32 = 576;
const XSAVE_AVX_SIZE: u32 = 256;
const LEAF_D1_EAX: u32 = 0b111;
const LEAF_D1_EAX_XSAVEC: u32 = 1 << 1;

/* IA32_ARCH_CAPABILITIES as a guest may read it: of the host's, the bits
 * that say what the CPU is not open to and what VERW clears -- RDCL_NO,
 * IBRS_ALL (SPEC_CTRL being the guest's), RSBA, SSB_NO, MDS_NO, PSCHANGE_MC_NO, TAA_NO, the three MMIO stale data
 * NOs, FB_CLEAR, RRSBA, BHI_NO, PBRSB_NO, GDS_NO, RFDS_NO, RFDS_CLEAR and
 * ITS_NO -- and none that names an MSR or a control the guest would use. */
const ARCH_CAP: u64 = (1 << 0) | (1 << 1) | (1 << 2) | (1 << 4) | (1 << 5) | (1 << 6) | (1 << 8) | (1 << 13) | (1 << 14)
    | (1 << 15) | (1 << 17) | (1 << 19) | (1 << 20) | (1 << 24) | (1 << 26) | (1 << 27) | (1 << 28) | (1 << 62);

/// Leaves a guest is given as the host has them: descriptions of caches,
/// TLBs, frequencies and the brand -- nothing a guest can turn on.
const WHOLE: [u32; 7] = [2, 0x16, 0x8000_0002, 0x8000_0003, 0x8000_0004, 0x8000_0005, 0x8000_0006];

fn words(c: &Cpuid) -> [u32; 4] {
    [c.eax, c.ebx, c.ecx, c.edx]
}

/// The host's leaf, or zeros where it has none.
fn host(leaf: u32, sub: u32) -> Option<[u32; 4]> {
    cpu::cpuid_count(leaf, sub).map(|h| [h.eax, h.ebx, h.ecx, h.edx])
}

/// The XSAVE area's size for `components`: the legacy region and the
/// header, and AVX's past them.
fn xsave_size(components: u64) -> u32 {
    let avx = if components & fp::XCR0_AVX != 0 { XSAVE_AVX_OFFSET + XSAVE_AVX_SIZE } else { XSAVE_LEGACY };
    match pkru() {
        /* The standard format: PKRU's component at its own offset. */
        Some((size, offset, _)) if components & fp::XCR0_PKRU != 0 => avx.max(offset + size),
        _ => avx,
    }
}

/// The compacted area's size for `components`: each after the last, PKRU's
/// at a multiple of 64 where its subleaf's ECX bit 1 says so.
fn xsave_compacted_size(components: u64) -> u32 {
    let avx = if components & fp::XCR0_AVX != 0 { XSAVE_AVX_OFFSET + XSAVE_AVX_SIZE } else { XSAVE_LEGACY };
    match pkru() {
        Some((size, _, aligned)) if components & fp::XCR0_PKRU != 0 => {
            (if aligned { avx.next_multiple_of(64) } else { avx }) + size
        }
        _ => avx,
    }
}

/// PKRU's component as the host's leaf 0xD subleaf 9 gives it, where it is
/// offered: its size, its offset, and its alignment in the compacted format.
fn pkru() -> Option<(u32, u32, bool)> {
    if fp::offered() & fp::XCR0_PKRU == 0 {
        return None;
    }
    let h = host(0xD, 9)?;
    Some((h[EAX], h[EBX], h[ECX] & 0b10 != 0))
}

/// The APIC ID's bits below the package's, for a guest of `shape`: a core's
/// threads', and enough for its cores -- its CPUs over its threads, rounded
/// up (SDM vol. 3, 10.12.8; APM vol. 3, CPUID 0x8000_0008).
fn package_shift(shape: &Shape) -> u32 {
    let cores = shape.cpus().div_ceil(shape.threads()).max(1);
    let mut bits = 0;
    while (1u32 << bits) < cores {
        bits += 1;
    }
    shape.smt_shift() + bits
}

/// A deterministic cache leaf's EAX as the guest is told it (SDM vol. 2,
/// CPUID leaf 4; APM vol. 3, 0x8000_001D): the host's own fields of the
/// cache -- type, level, self-initialising, fully associative -- and the
/// guest's counts: the CPUs that share it -- a core's threads, and at the
/// host's last level the package's where its CPUs share one cache -- and,
/// in leaf 4, the package's cores. A subleaf of no cache, type 0, ends the
/// list and has no counts; the last level is the highest before it.
fn cache_eax(host_eax: u32, leaf: u32, shape: &Shape, cores: bool) -> u32 {
    let own = host_eax & 0x3FFF;
    if host_eax & 0x1F == 0 {
        return own;
    }
    let last = (0..16u32).map_while(|s| host(leaf, s).filter(|h| h[EAX] & 0x1F != 0)).map(|h| (h[EAX] >> 5) & 7)
        .max().unwrap_or(0);
    let package = package_shift(shape);
    let sharing = if (host_eax >> 5) & 7 >= last && shape.llc_shared() { 1 << package } else { shape.threads() };
    let core_ids = if cores { ((1u32 << (package - shape.smt_shift())) - 1) << 26 } else { 0 };
    own | ((sharing - 1) << 14) | core_ids
}

/// What the guest is told of the tops of the two ranges: no higher than
/// the model's or the host's, and the vendor as the host says it.
fn tops(asker: &Asker) -> (u32, u32) {
    let basic = words(&policy::cpuid(0, 0, asker));
    let h = host(0, 0).unwrap_or([0; 4]);
    invariant!(basic[0] == h[0].min(BASIC_TOP) && basic[1..] == h[1..],
               "leaf 0 answered {:x?}, the host's {:x?}: wanted the top no higher than {:#x}", basic, h, BASIC_TOP);
    let ext = words(&policy::cpuid(0x8000_0000, 0, asker));
    match host(0x8000_0000, 0) {
        Some(h) => invariant!(ext[0] == h[0].min(EXT_TOP) && ext[1..] == h[1..],
                              "leaf 0x8000_0000 answered {:x?}, the host's {:x?}: wanted the top no higher than {:#x}",
                              ext, h, EXT_TOP),
        None => invariant!(ext == [0; 4], "leaf 0x8000_0000 the host has not answered {:x?}", ext),
    }
    (basic[0], ext[0])
}

/// Leaf `leaf`, subleaf `sub`, as the guest's CPU `asker` is told it, held
/// to the model.
fn check_leaf(leaf: u32, sub: u32, asker: &Asker, (basic_top, ext_top): (u32, u32)) {
    let (apic_id, apic) = (asker.apic_id, asker.apic);
    let g = words(&policy::cpuid(leaf, sub, asker));
    if (0x4000_0000..0x8000_0000).contains(&leaf) {
        let kvm = [0x4000_0001, u32::from_le_bytes(*b"KVMK"), u32::from_le_bytes(*b"VMKV"),
                   u32::from_le_bytes(*b"M\0\0\0")];
        let want = if asker.hyperv {
            match leaf {
                0x4000_0000 => [0x4000_0005, u32::from_le_bytes(*b"Micr"), u32::from_le_bytes(*b"osof"),
                                u32::from_le_bytes(*b"t Hv")],
                0x4000_0001 => [u32::from_le_bytes(*b"Hv#1"), 0, 0, 0],
                0x4000_0003 => [1 << 1 | 1 << 2 | 1 << 3 | 1 << 4 | 1 << 5 | 1 << 6 | 1 << 9 | 1 << 11, 0, 0,
                                1 << 4 | 1 << 10 | 1 << 19],
                0x4000_0004 => [1 << 2 | if apic && !asker.hyperv_avic { 1 << 3 } else { 0 }
                                    | if apic && asker.hyperv_avic { 1 << 9 } else { 0 } | 1 << 10,
                                u32::MAX, 0, 0],
                0x4000_0005 => [crate::smp::MAX_VCPUS as u32, crate::smp::MAX_VCPUS as u32, 0, 0],
                _ => [0; 4],
            }
        } else {
            match leaf {
                0x4000_0000 => kvm,
                0x4000_0001 => [1 << 1 | if apic { 1 << 6 } else { 0 }, 0, 0, 0],
                _ => [0; 4],
            }
        };
        invariant!(g == want, "leaf {:#x}.{} answered {:x?}: wanted {:x?} -- the interface the guest selected, \
                   and no facility or leaf past it", leaf, sub, g, want);
        return;
    }
    let top = if leaf >= 0x8000_0000 { ext_top } else { basic_top };
    let Some(h) = host(leaf, sub).filter(|_| leaf <= top && (leaf < 0x4000_0000 || leaf >= 0x8000_0000)) else {
        invariant!(g == [0; 4], "leaf {:#x}.{}, past the top the guest is told ({:#x}) or the host's, answered {:x?}",
                   leaf, sub, top, g);
        return;
    };
    /* Bits of the guest's answer that the model does not let through. */
    let leaked = |got: u32, host: u32, mask: u32, own: u32| got & !((host & mask) | own);
    let mut bad: Option<String> = None;
    let mut want = |ok: bool, what: &str| {
        if !ok && bad.is_none() {
            bad = Some(what.to_string());
        }
    };
    let (x2apic, arat) = if apic { (LEAF1_ECX_X2APIC, LEAF6_EAX_ARAT) } else { (0, 0) };
    /* The APIC's own bit while it is on (IA32_APIC_BASE.EN): a CPU clears
     * it for one turned off (SDM 11.4.3) -- and AMD's mirror of it in
     * 0x8000_0001 EDX, a bit Intel's leaf has reserved. */
    let apic_bit = if apic && asker.apic_on { LEAF1_EDX_APIC } else { 0 };
    let mirror = if cpu::host_is_intel() { 0 } else { apic_bit };
    let offered = fp::offered();
    let avx = offered & fp::XCR0_AVX != 0;
    /* Leaf 1's XSAVE line, exactly; and the AVX line's other bits, which
     * are the host's to have. */
    let xsave_bits = if offered == 0 {
        0
    } else {
        LEAF1_ECX_XSAVE
            | if asker.cr4 & CR4_OSXSAVE != 0 { LEAF1_ECX_OSXSAVE } else { 0 }
            | if avx { LEAF1_ECX_AVX } else { 0 }
    };
    let avx_line = if avx { LEAF1_ECX_AVX_LINE } else { 0 };
    let runs = x86::offers();
    let bit = |yes: bool, b: u32| if yes { b } else { 0 };
    let shape = &asker.shape;
    let ids = 1u32 << package_shift(shape);
    let deadline = bit(apic, LEAF1_ECX_TSC_DEADLINE);
    let htt = bit(ids > 1, LEAF1_EDX_HTT);
    let topoext = host(0x8000_0001, 0).is_some_and(|e| e[ECX] & EXT1_ECX_TOPOEXT != 0);
    match leaf {
        0 | 0x8000_0000 => {}
        1 => {
            want(g[0] == h[0], "the signature, the host's");
            want(g[1] & 0xFFFF == h[1] & 0xFFFF && (g[1] >> 16) & 0xFF == ids & 0xFF && g[1] >> 24 == apic_id & 0xFF,
                 "EBX: the host's low half, the APIC IDs the package has room for, its own APIC ID");
            want(leaked(g[2], h[2], LEAF1_ECX | avx_line, x2apic | deadline | LEAF1_ECX_HYPERVISOR | xsave_bits) == 0,
                 "ECX within the model's");
            want(g[2] & (LEAF1_ECX_XSAVE | LEAF1_ECX_OSXSAVE | LEAF1_ECX_AVX) == xsave_bits,
                 "XSAVE where its state is offered, OSXSAVE as CR4 has it, AVX where its state is");
            want(g[2] & LEAF1_ECX_X2APIC == x2apic, "x2APIC exactly when the guest has APICs");
            want(g[2] & LEAF1_ECX_TSC_DEADLINE == deadline, "the TSC-deadline timer exactly when the guest has APICs");
            want(g[2] & LEAF1_ECX_HYPERVISOR != 0, "the hypervisor bit");
            want(leaked(g[3], h[3], LEAF1_EDX, apic_bit | htt) == 0, "EDX within the model's");
            want(g[3] & LEAF1_EDX_APIC == apic_bit, "the APIC exactly when the guest has APICs and this one is on");
            want(g[3] & LEAF1_EDX_HTT == htt, "HTT exactly when a package has room for more than one APIC ID");
        }
        4 => {
            want(g[0] == cache_eax(h[0], 4, shape, true), "EAX: the cache's own fields, the guest's counts");
            want(g[1..] == h[1..], "EBX to EDX: the host's");
        }
        /* The x2APIC topology (SDM vol. 2, CPUID leaf 0xB): the SMT level,
         * then the core level, then the end -- each with the CPU's own
         * x2APIC ID. */
        0xB => {
            let level = match sub {
                0 => [shape.smt_shift(), shape.threads(), 1 << 8, apic_id],
                1 => [package_shift(shape), shape.cpus(), 2 << 8 | 1, apic_id],
                _ => [0, 0, sub & 0xFF, apic_id],
            };
            want(g == level, "a core's threads, then the package's CPUs, then the end, with its APIC ID");
        }
        6 => want(g == [arat, 0, 0, 0], "ARAT for a guest with APICs, and nothing else"),
        7 if sub == 0 => {
            let (avx_ebx, avx_ecx) = if avx { (LEAF7_EBX_AVX, LEAF7_ECX_AVX) } else { (0, 0) };
            want(g[0] == h[0].min(LEAF7_LAST), "EAX: the host's last subleaf, no further than 2");
            want(leaked(g[1], h[1], LEAF7_EBX | avx_ebx | bit(runs.invpcid, LEAF7_EBX_INVPCID), 0) == 0,
                 "EBX within the model's");
            let pku = bit(offered & fp::XCR0_PKRU != 0, LEAF7_ECX_PKU);
            let ospke = bit(pku != 0 && asker.cr4 & CR4_PKE != 0, LEAF7_ECX_OSPKE);
            want(leaked(g[2], h[2], LEAF7_ECX | avx_ecx | bit(runs.rdpid, LEAF7_ECX_RDPID), pku | ospke) == 0,
                 "ECX within the model's");
            want(g[2] & (LEAF7_ECX_PKU | LEAF7_ECX_OSPKE) == pku | ospke,
                 "PKU where PKRU is switched, and OSPKE with it as the asking CPU's CR4.PKE has it");
            want(leaked(g[3], h[3], LEAF7_EDX | LEAF7_EDX_SPEC, 0) == 0, "EDX within the model's");
        }
        7 if sub == 2 && host(7, 0).map_or(0, |h0| h0[0]) >= 2 => {
            want(g[..3] == [0; 3], "EAX to ECX: nothing");
            want(leaked(g[3], h[3], LEAF7_2_EDX, 0) == 0, "EDX within the model's");
        }
        7 if sub == 1 && host(7, 0).map_or(0, |h0| h0[0]) >= 1 => {
            let (avx_eax, avx_edx) = if avx { (LEAF7_1_EAX_AVX, LEAF7_1_EDX_AVX) } else { (0, 0) };
            want(leaked(g[0], h[0], LEAF7_1_EAX | avx_eax, 0) == 0, "EAX within the model's");
            want(g[1] == 0 && g[2] == 0, "EBX and ECX: nothing");
            want(leaked(g[3], h[3], avx_edx, 0) == 0, "EDX within the model's");
        }
        0xD if offered == 0 => want(g == [0; 4], "nothing: no XSAVE state offered"),
        0xD => {
            let on = asker.xcr0 & offered;
            match sub {
                0 => want(g == [offered as u32, xsave_size(on), xsave_size(offered), (offered >> 32) as u32],
                          "the components offered, the area's size for those XCR0 has on and for all"),
                1 => {
                    let compacted = if g[0] & LEAF_D1_EAX_XSAVEC != 0 { xsave_compacted_size(on) } else { 0 };
                    want(g[0] == h[0] & LEAF_D1_EAX && g[1] == compacted && g[2] == 0 && g[3] == 0,
                         "XSAVEOPT, XSAVEC, XGETBV's ECX 1 as the host has them, with XSAVEC the compacted size, \
                          and no supervisor state");
                }
                2 if avx => want(g == [XSAVE_AVX_SIZE, XSAVE_AVX_OFFSET, 0, 0], "AVX's component, at 576"),
                9 if pkru().is_some() => {
                    let (size, offset, aligned) = pkru().unwrap_or((0, 0, false));
                    want(g == [size, offset, if aligned { 0b10 } else { 0 }, 0] && size == 8 && offset >= 832,
                         "PKRU's component, as the host has it: 8 bytes, past AVX's");
                }
                _ => want(g == [0; 4], "nothing: no component past AVX's but PKRU's"),
            }
        }
        0x15 if apic => {
            /* What Linux makes of it, in its own 32 bits
             * (`native_calibrate_tsc`): the host's TSC, exactly, or the leaf
             * blank for the guest to measure. */
            let host_khz = (u64::from(h[2]) * u64::from(h[1])).checked_div(u64::from(h[0])).unwrap_or(0) / 1000;
            let linux_khz = if g[0] == 0 || g[1] == 0 {
                None
            } else {
                Some(u64::from((g[2] / 1000).wrapping_mul(g[1]) / g[0]))
            };
            want(g == [0; 4] || (g[2] == 1_000_000_000 && g[3] == 0 && linux_khz == Some(host_khz)),
                 "the TSC over the emulated APIC's 1 GHz as Linux's 32-bit arithmetic gives it back, or nothing")
        }
        0x15 => want(g == h, "the host's"),
        l if WHOLE.contains(&l) => want(g == h, "the host's, whole"),
        0x8000_0001 => {
            want(g[0] == h[0] && g[1] == h[1], "EAX and EBX: the host's");
            want(leaked(g[2], h[2], EXT1_ECX | EXT1_ECX_TOPOEXT, 0) == 0, "ECX within the model's");
            want(leaked(g[3], h[3], EXT1_EDX | bit(runs.rdtscp, EXT1_EDX_RDTSCP), mirror) == 0,
                 "EDX within the model's");
            want(g[3] & LEAF1_EDX_APIC == mirror, "AMD's mirror of the APIC bit, as leaf 1's, and on AMD alone");
        }
        0x8000_0007 => want(g == [0, 0, 0, h[3] & EXT7_EDX], "the invariant TSC alone"),
        0x8000_0008 => {
            /* The linear width 48 at most: LA57 is not offered, and its
             * 57 would have a guest's canonical checks not its CPU's. */
            let linear = ((h[0] >> 8) & 0xFF).min(48);
            want(g[0] == (h[0] & 0xFF) | linear << 8, "EAX: the host's physical width, a linear one of 48 at most");
            want(leaked(g[1], h[1], EXT8_EBX | EXT8_EBX_SPEC, 0) == 0, "EBX within the model's");
            let ecx = if cpu::host_is_intel() { 0 } else { ((shape.cpus() - 1) & 0xFF) | package_shift(shape) << 12 };
            want(g[2] == ecx && g[3] == 0, "ECX: AMD's, the package's CPUs and its APIC IDs' width; EDX nothing");
        }
        /* AMD's topology leaves, where the host has them: its caches with
         * the guest's sharing, and the CPU's APIC ID, core and threads, in
         * one node (APM vol. 3, CPUID 0x8000_001D, 0x8000_001E). */
        0x8000_001D if topoext => {
            want(g[0] == cache_eax(h[0], 0x8000_001D, shape, false) && g[1..] == h[1..],
                 "the host's cache, the guest's sharing count");
        }
        0x8000_001E if topoext => {
            want(g == [apic_id, ((apic_id >> shape.smt_shift()) & 0xFF) | (shape.threads() - 1) << 8, 0, 0],
                 "its APIC ID, its core and the core's threads, one node");
        }
        0x8000_0021 => {
            want(leaked(g[0], h[0], EXT21_EAX | EXT21_EAX_SPEC, 0) == 0, "EAX within the model's");
            want(leaked(g[2], h[2], EXT21_ECX, 0) == 0, "ECX within the model's");
            want(g[1] == 0 && g[3] == 0, "EBX and EDX: nothing");
        }
        _ => want(g == [0; 4], "nothing: a leaf the model does not name"),
    }
    if let Some(what) = bad {
        panic!("invariant: leaf {:#x}.{} answered {:x?} from the host's {:x?} (apic {}, CR4 {:#x}, XCR0 {:#x}, \
                offered {:#x}): wanted {}", leaf, sub, g, h, apic, asker.cr4, asker.xcr0, offered, what);
    }
}

/// What a feature the guest is told of promises it.
#[derive(Clone, Copy, Debug)]
enum Needs {
    /// An MSR it may read.
    Read(u32),
    /// An MSR it may write this value to.
    Write(u32, u64),
    /// A bit of EFER it may set, paging off.
    Efer(u64),
}

const EAX: usize = 0;
const EBX: usize = 1;
const ECX: usize = 2;
const EDX: usize = 3;

const MSR_EFER: u32 = 0xC000_0080;

/// Each CPUID bit and what it promises, from the manuals: the leaf, the
/// subleaf, the register and the bit, and the MSR or the EFER bit a guest
/// that sees it will use. The local APIC's MSRs are not here, nor the
/// TSC-deadline timer's, IA32_TSC_DEADLINE, nor KVM's PV EOI MSR: the run
/// loop answers them before the policy is asked.
const IMPLIED: &[(u32, u32, usize, u32, Needs, &str)] = &[
    (1, 0, EDX, 4, Needs::Read(0x10), "TSC"),
    (1, 0, EDX, 11, Needs::Read(0x174), "SEP"),
    (1, 0, EDX, 12, Needs::Read(0xFE), "MTRR"),
    (1, 0, EDX, 12, Needs::Read(0x2FF), "MTRR"),
    (1, 0, EDX, 14, Needs::Read(0x179), "MCA"),
    (1, 0, EDX, 14, Needs::Read(0x17A), "MCA"),
    (1, 0, EDX, 16, Needs::Read(0x277), "PAT"),
    (1, 0, EDX, 21, Needs::Read(0x600), "DS"),
    (1, 0, ECX, 5, Needs::Read(0x480), "VMX"),
    (1, 0, ECX, 15, Needs::Read(0x345), "PDCM"),
    (6, 0, EAX, 0, Needs::Read(0x19C), "digital thermal sensor"),
    (6, 0, EAX, 7, Needs::Read(0x770), "HWP"),
    (6, 0, ECX, 0, Needs::Read(0xE7), "APERF/MPERF"),
    (6, 0, ECX, 0, Needs::Read(0xE8), "APERF/MPERF"),
    (6, 0, ECX, 3, Needs::Read(0x1B0), "energy/performance bias"),
    (7, 0, EBX, 1, Needs::Read(0x3B), "TSC_ADJUST"),
    (7, 0, ECX, 22, Needs::Read(0xC000_0103), "RDPID"),
    (7, 0, ECX, 22, Needs::Write(0xC000_0103, 0xFFFF_FFFF), "RDPID"),
    (7, 0, ECX, 5, Needs::Read(0xE1), "WAITPKG"),
    (7, 0, ECX, 7, Needs::Read(0x6A2), "CET shadow stacks"),
    (7, 0, EDX, 20, Needs::Read(0x6A2), "CET indirect branch tracking"),
    (7, 0, EDX, 26, Needs::Read(0x48), "IBRS and IBPB"),
    (7, 0, EDX, 26, Needs::Write(0x48, 1), "IBRS and IBPB"),
    (7, 0, EDX, 26, Needs::Write(0x49, 1), "IBRS and IBPB"),
    (7, 0, EDX, 27, Needs::Read(0x48), "STIBP"),
    (7, 0, EDX, 27, Needs::Write(0x48, 1 << 1), "STIBP"),
    (7, 0, EDX, 28, Needs::Write(0x10B, 1), "L1D_FLUSH"),
    (7, 0, EDX, 29, Needs::Read(0x10A), "ARCH_CAPABILITIES"),
    (7, 0, EDX, 30, Needs::Read(0xCF), "CORE_CAPABILITIES"),
    (7, 0, EDX, 31, Needs::Read(0x48), "SSBD"),
    (7, 0, EDX, 31, Needs::Write(0x48, 1 << 2), "SSBD"),
    (7, 2, EDX, 0, Needs::Write(0x48, 1 << 7), "PSFD"),
    (7, 2, EDX, 1, Needs::Write(0x48, 3 << 3), "IPRED_CTRL"),
    (7, 2, EDX, 2, Needs::Write(0x48, 3 << 5), "RRSBA_CTRL"),
    (7, 2, EDX, 3, Needs::Write(0x48, 1 << 8), "DDPD_U"),
    (7, 2, EDX, 4, Needs::Write(0x48, 1 << 10), "BHI_CTRL"),
    (0xD, 1, EAX, 3, Needs::Read(0xDA0), "XSAVES"),
    (0x8000_0001, 0, ECX, 2, Needs::Read(0xC001_0114), "SVM"),
    (0x8000_0001, 0, ECX, 9, Needs::Read(0xC001_0140), "OSVW"),
    (0x8000_0001, 0, ECX, 10, Needs::Read(0xC001_1030), "IBS"),
    (0x8000_0001, 0, ECX, 19, Needs::Read(0xC001_100C), "NodeId"),
    (0x8000_0001, 0, ECX, 23, Needs::Read(0xC001_0200), "core performance counters"),
    (0x8000_0001, 0, EDX, 11, Needs::Read(0xC000_0081), "SYSCALL"),
    (0x8000_0001, 0, EDX, 20, Needs::Efer(1 << 11), "NX"),
    (0x8000_0001, 0, EDX, 27, Needs::Read(0xC000_0103), "RDTSCP"),
    (0x8000_0001, 0, EDX, 27, Needs::Write(0xC000_0103, 0xFFFF_FFFF), "RDTSCP"),
    (0x8000_0001, 0, EDX, 29, Needs::Efer(1 << 8), "long mode"),
    (0x8000_0007, 0, EDX, 7, Needs::Read(0xC001_0061), "hardware P-states"),
    (0x8000_0008, 0, EBX, 1, Needs::Read(0xC000_00E9), "IRPERF"),
    (0x8000_0008, 0, EBX, 12, Needs::Write(0x49, 1), "IBPB"),
    (0x8000_0008, 0, EBX, 14, Needs::Read(0x48), "IBRS"),
    (0x8000_0008, 0, EBX, 14, Needs::Write(0x48, 1), "IBRS"),
    (0x8000_0008, 0, EBX, 15, Needs::Read(0x48), "STIBP"),
    (0x8000_0008, 0, EBX, 15, Needs::Write(0x48, 1 << 1), "STIBP"),
    (0x8000_0008, 0, EBX, 23, Needs::Read(0xC001_02F0), "PPIN"),
    (0x8000_0008, 0, EBX, 24, Needs::Read(0x48), "SSBD"),
    (0x8000_0008, 0, EBX, 24, Needs::Write(0x48, 1 << 2), "SSBD"),
    (0x8000_0008, 0, EBX, 25, Needs::Read(0xC001_011F), "VIRT_SSBD"),
    (0x8000_0008, 0, EBX, 27, Needs::Read(0xC001_02B0), "CPPC"),
    (0x8000_0008, 0, EBX, 28, Needs::Read(0x48), "PSFD"),
    (0x8000_0008, 0, EBX, 28, Needs::Write(0x48, 1 << 7), "PSFD"),
    (0x8000_0008, 0, EBX, 30, Needs::Write(0x49, 1), "IBPB_RET"),
    (0x8000_0021, 0, EAX, 8, Needs::Efer(1 << 21), "AutoIBRS"),
    (0x8000_0021, 0, EAX, 27, Needs::Write(0x49, 1 << 7), "SBPB"),
    (0x8000_0021, 0, EAX, 28, Needs::Write(0x49, 1), "IBPB_BRTYPE"),
    (0x8000_0022, 0, EAX, 0, Needs::Read(0xC000_0300), "PerfMonV2"),
];

/// A save area with nothing in it -- paging off, so that EFER's long mode
/// bit may change.
fn blank_save() -> Save {
    // SAFETY: the save area is plain integers and padding, for which zero
    // is a value like any other.
    unsafe { core::mem::zeroed() }
}

/// Every feature the guest is told of backed by what it promises.
fn check_implied(asker: &Asker) {
    for &(leaf, sub, reg, bit, needs, name) in IMPLIED {
        let g = words(&policy::cpuid(leaf, sub, asker));
        if g[reg] & (1 << bit) == 0 {
            continue;
        }
        let mut save = blank_save();
        let mut own = Own::default();
        let backed = match needs {
            Needs::Read(msr) => policy::rdmsr(&save, &own, msr).is_some(),
            Needs::Write(msr, value) => policy::wrmsr(&mut save, &mut own, msr, value),
            Needs::Efer(b) => policy::wrmsr(&mut save, &mut own, MSR_EFER, b),
        };
        invariant!(backed, "the guest is told of {} (leaf {:#x}.{} register {} bit {}), and {:x?} is refused",
                   name, leaf, sub, reg, bit, needs);
    }
}

/* ---- the MSRs ---- */

/// What the model says an MSR is.
#[derive(Clone, Copy, Debug)]
enum Kind {
    /// The guest's own state, which reads back what was written: any value,
    /// a PAT whose every entry is a memory type, or a canonical address.
    Own(Takes),
    /// EFER: the guest's own, its bits held to EFER's rules.
    Efer,
    /// The TSC: read, never set.
    Tsc,
    /// Reads this, and takes no write.
    ReadOnly(u64),
    /// Reads this, and takes a write of it and of nothing else.
    Fixed(u64),
    MtrrDef,
    MtrrFixed,
    MtrrBase,
    MtrrMask,
    /// Intel's MISC_ENABLE: fixed, at what the host's fast strings make it.
    MiscEnable,
    /// The microcode revision: the host's, in the high half, on an Intel
    /// host (none on AMD); a write of 0, the protocol's, taken, and of what
    /// it reads.
    Revision,
    /// IA32_ARCH_CAPABILITIES: read-only, the host's masked to `ARCH_CAP`,
    /// where the host has it; a #GP where it has not.
    ArchCapabilities,
    /// IA32_TSC_AUX: the guest's own, beside its save area, any value of
    /// its low 32 bits.
    TscAux,
    /// IA32_SPEC_CTRL: the guest's own, beside its save area, any of the
    /// bits its CPUID promises (`promised`).
    SpecCtrl,
    /// IA32_PRED_CMD: written alone -- a read is a #GP -- with any of the
    /// bits its CPUID promises; each write of one an IBPB asked for.
    PredCmd,
}

#[derive(Clone, Copy, Debug)]
enum Takes {
    Any,
    Pat,
    Address,
}

/// Whose CPU has an MSR.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Of {
    Every,
    Amd,
    Intel,
    /// One whose guest RDTSCP or RDPID runs in (`x86::offers`).
    Rdtscp,
    /// One whose guest's CPUID promises a control of IA32_SPEC_CTRL, or of
    /// IA32_PRED_CMD (`promised`).
    SpecCtrl,
    PredCmd,
}

/// The MSRs a guest is answered, from the manuals: its own state, the TSC,
/// and the constants a feature its CPUID offers says it has -- the MTRRs',
/// the machine checks', the microcode revision -- or that a kernel reads of
/// every CPU of the vendor.
const MSRS: &[(u32, Of, Kind)] = &[
    (0xC000_0080, Of::Every, Kind::Efer),
    (0xC000_0081, Of::Every, Kind::Own(Takes::Any)),     // STAR
    (0xC000_0082, Of::Every, Kind::Own(Takes::Address)), // LSTAR
    (0xC000_0083, Of::Every, Kind::Own(Takes::Address)), // CSTAR
    (0xC000_0084, Of::Every, Kind::Own(Takes::Any)),     // SFMASK
    (0xC000_0100, Of::Every, Kind::Own(Takes::Address)), // FS base
    (0xC000_0101, Of::Every, Kind::Own(Takes::Address)), // GS base
    (0xC000_0102, Of::Every, Kind::Own(Takes::Address)), // kernel GS base
    (0x174, Of::Every, Kind::Own(Takes::Any)),           // SYSENTER CS
    (0x175, Of::Every, Kind::Own(Takes::Address)),       // SYSENTER ESP
    (0x176, Of::Every, Kind::Own(Takes::Address)),       // SYSENTER EIP
    (0x277, Of::Every, Kind::Own(Takes::Pat)),           // the PAT
    (0x10, Of::Every, Kind::Tsc),
    (0xFE, Of::Every, Kind::ReadOnly(0x508)),            // MTRRcap: 8 variable pairs, fixed, WC
    (0x179, Of::Every, Kind::ReadOnly(0)),               // MCG_CAP: no banks
    (0x2FF, Of::Every, Kind::MtrrDef),
    (0x250, Of::Every, Kind::MtrrFixed),
    (0x258, Of::Every, Kind::MtrrFixed),
    (0x259, Of::Every, Kind::MtrrFixed),
    (0x268, Of::Every, Kind::MtrrFixed),
    (0x269, Of::Every, Kind::MtrrFixed),
    (0x26A, Of::Every, Kind::MtrrFixed),
    (0x26B, Of::Every, Kind::MtrrFixed),
    (0x26C, Of::Every, Kind::MtrrFixed),
    (0x26D, Of::Every, Kind::MtrrFixed),
    (0x26E, Of::Every, Kind::MtrrFixed),
    (0x26F, Of::Every, Kind::MtrrFixed),
    (0x200, Of::Every, Kind::MtrrBase),
    (0x201, Of::Every, Kind::MtrrMask),
    (0x202, Of::Every, Kind::MtrrBase),
    (0x203, Of::Every, Kind::MtrrMask),
    (0x204, Of::Every, Kind::MtrrBase),
    (0x205, Of::Every, Kind::MtrrMask),
    (0x206, Of::Every, Kind::MtrrBase),
    (0x207, Of::Every, Kind::MtrrMask),
    (0x208, Of::Every, Kind::MtrrBase),
    (0x209, Of::Every, Kind::MtrrMask),
    (0x20A, Of::Every, Kind::MtrrBase),
    (0x20B, Of::Every, Kind::MtrrMask),
    (0x20C, Of::Every, Kind::MtrrBase),
    (0x20D, Of::Every, Kind::MtrrMask),
    (0x20E, Of::Every, Kind::MtrrBase),
    (0x20F, Of::Every, Kind::MtrrMask),
    (0x17A, Of::Every, Kind::Fixed(0)),                  // MCG_STATUS: nothing
    (0x8B, Of::Every, Kind::Revision),                   // the microcode revision: the host's on Intel
    (0x17, Of::Intel, Kind::ReadOnly(0)),                // the platform ID
    (0x3A, Of::Intel, Kind::ReadOnly(1)),                // FEATURE_CONTROL: locked, no VMX/SGX
    (0x1A0, Of::Intel, Kind::MiscEnable),
    (0x10A, Of::Every, Kind::ArchCapabilities),
    (0xC001_0010, Of::Amd, Kind::ReadOnly(0)),          // SYSCFG
    (0xC001_0015, Of::Amd, Kind::Fixed(1 << 24)),        // HWCR: TscFreqSel
    (0xC001_001F, Of::Amd, Kind::Fixed(1 << 46)),        // NB_CFG: CF8's extended configuration
    (0xC001_0114, Of::Amd, Kind::ReadOnly(0x18)),        // VM_CR: SVM disabled and locked
    (0xC001_1029, Of::Amd, Kind::Fixed(1 << 1)),         // DE_CFG: LFENCE serializing
    (0xC000_0103, Of::Rdtscp, Kind::TscAux),
    (0x48, Of::SpecCtrl, Kind::SpecCtrl),
    (0x49, Of::PredCmd, Kind::PredCmd),
];

/// What the guest's CPUID promises of IA32_SPEC_CTRL and IA32_PRED_CMD,
/// from the manuals: each control's bits, Intel's leaves and AMD's.
fn promised() -> (u64, u64) {
    let a = Asker::RESET;
    let l7 = words(&policy::cpuid(7, 0, &a))[EDX];
    let l72 = words(&policy::cpuid(7, 2, &a))[EDX];
    let e8 = words(&policy::cpuid(0x8000_0008, 0, &a))[EBX];
    let e21 = words(&policy::cpuid(0x8000_0021, 0, &a))[EAX];
    let bit = |word: u32, b: u32| word & (1 << b) != 0;
    let has = |yes: bool, v: u64| if yes { v } else { 0 };
    let spec_ctrl = has(bit(l7, 26) || bit(e8, 14), 1 << 0)   // IBRS
        | has(bit(l7, 27) || bit(e8, 15), 1 << 1)              // STIBP
        | has(bit(l7, 31) || bit(e8, 24), 1 << 2)              // SSBD
        | has(bit(l72, 0) || bit(e8, 28), 1 << 7)              // PSFD
        | has(bit(l72, 1), 3 << 3)                             // IPRED_DIS_U and _S
        | has(bit(l72, 2), 3 << 5)                             // RRSBA_DIS_U and _S
        | has(bit(l72, 3), 1 << 8)                             // DDPD_U
        | has(bit(l72, 4), 1 << 10);                           // BHI_DIS_S
    let pred_cmd = has(bit(l7, 26) || bit(e8, 12), 1 << 0)    // IBPB
        | has(bit(e21, 27), 1 << 7);                           // SBPB
    (spec_ctrl, pred_cmd)
}

/* EFER's bits as the model has them. */
const EFER_SCE: u64 = 1 << 0;
const EFER_LME: u64 = 1 << 8;
const EFER_LMA: u64 = 1 << 10;
const EFER_NXE: u64 = 1 << 11;
const EFER_SVME: u64 = 1 << 12;
const CR0_PG: u64 = 1 << 31;

/// What the model says MSR `msr` is, on this input's host -- or None, for
/// one it does not name.
fn kind(msr: u32) -> Option<Kind> {
    match msr {
        0x250 | 0x258 | 0x259 | 0x268..=0x26F => return Some(Kind::MtrrFixed),
        0x200..=0x20F if msr & 1 == 0 => return Some(Kind::MtrrBase),
        0x200..=0x20F => return Some(Kind::MtrrMask),
        _ => {}
    }
    let intel = cpu::host_is_intel();
    let runs = x86::offers();
    let has = |of: Of| match of {
        Of::Every => true,
        Of::Amd => !intel,
        Of::Intel => intel,
        Of::Rdtscp => runs.rdtscp || runs.rdpid,
        Of::SpecCtrl => promised().0 != 0,
        Of::PredCmd => promised().1 != 0,
    };
    MSRS.iter().find(|&&(m, of, _)| m == msr && has(of)).map(|&(_, _, k)| k)
}

/// The microcode revision a guest reads, from the manual: the host's, in
/// the high half of IA32_BIOS_SIGN_ID, on an Intel host; none on AMD.
fn revision() -> u64 {
    u64::from(cpu::microcode_revision()) << 32
}

/// Intel's MISC_ENABLE: fast strings as the host has them, branch tracing
/// and PEBS unavailable.
fn misc_enable() -> u64 {
    u64::from(cpu::fast_strings()) | (1 << 11) | (1 << 12)
}

fn canonical(a: u64) -> bool {
    a < 0x0000_8000_0000_0000 || a >= 0xFFFF_8000_0000_0000
}

fn mtrr_fixed_index(msr: u32) -> usize {
    match msr {
        0x250 => 0,
        0x258 => 1,
        0x259 => 2,
        _ => {
            assert!(msr >= 0x268, "fixed MTRR index {:#x}", msr);
            3 + (msr - 0x268) as usize
        }
    }
}

fn mtrr_type(v: u64) -> bool {
    matches!(v, 0 | 1 | 4 | 5 | 6 | 7)
}

fn mtrr_address_mask() -> u64 {
    (1u64 << crate::policy::phys_bits().clamp(12, 52)) - 1
}

/// Whether the model has MSR `msr`, of kind `k`, take `value` from a guest
/// whose state is `save`.
fn takes(k: Kind, value: u64, save: &Save) -> bool {
    match k {
        Kind::Own(Takes::Any) => true,
        Kind::Own(Takes::Pat) => value.to_le_bytes().iter().all(|t| [0, 1, 4, 5, 6, 7].contains(t)),
        Kind::Own(Takes::Address) => canonical(value),
        Kind::Efer => value & !(EFER_SCE | EFER_LME | EFER_LMA | EFER_NXE) == 0
            && !(save.cr0 & CR0_PG != 0 && (value ^ save.efer) & EFER_LME != 0),
        Kind::Tsc | Kind::ReadOnly(_) | Kind::ArchCapabilities => false,
        Kind::Fixed(v) => value == v,
        Kind::MtrrDef => mtrr_type(value & 0xFF) && value & !(0xFF | 0x1800) == 0,
        Kind::MtrrFixed => value.to_le_bytes().iter().all(|&t| mtrr_type(u64::from(t))),
        Kind::MtrrBase => mtrr_type(value & 0xFF) && value & !((mtrr_address_mask() & !0xFFF) | 0xFF) == 0,
        Kind::MtrrMask => value & !((mtrr_address_mask() & !0xFFF) | (1 << 11)) == 0,
        Kind::MiscEnable => value == misc_enable(),
        Kind::Revision => value == 0 || value == revision(),
        Kind::TscAux => value >> 32 == 0,
        Kind::SpecCtrl => value & !promised().0 == 0,
        Kind::PredCmd => value & !promised().1 == 0,
    }
}

fn bytes(save: &Save) -> Vec<u8> {
    // SAFETY: the save area is plain integers and padding, all of it
    // initialised -- it is made zeroed, and only ever written whole fields.
    unsafe { core::slice::from_raw_parts(save as *const Save as *const u8, core::mem::size_of::<Save>()) }.to_vec()
}

/// A read of MSR `msr`, held to the model.
fn check_rdmsr(save: &Save, own: &Own, msr: u32) {
    let got = policy::rdmsr(save, own, msr);
    let ok = match kind(msr) {
        None => got.is_none(),
        Some(Kind::Own(_)) | Some(Kind::Efer) | Some(Kind::Tsc) => got.is_some(),
        Some(Kind::ReadOnly(v)) | Some(Kind::Fixed(v)) => got == Some(v),
        Some(Kind::MtrrDef) => got == Some(own.mtrrs.def_type),
        Some(Kind::MtrrFixed) => got == Some(own.mtrrs.fixed[mtrr_fixed_index(msr)]),
        Some(Kind::MtrrBase) => got == Some(own.mtrrs.base[((msr - 0x200) / 2) as usize]),
        Some(Kind::MtrrMask) => got == Some(own.mtrrs.mask[((msr - 0x200) / 2) as usize]),
        Some(Kind::MiscEnable) => got == Some(misc_enable()),
        Some(Kind::Revision) => got == Some(revision()),
        Some(Kind::ArchCapabilities) => got == cpu::arch_capabilities().map(|v| v & ARCH_CAP),
        Some(Kind::TscAux) => got == Some(own.tsc_aux),
        Some(Kind::SpecCtrl) => got == Some(own.spec_ctrl),
        Some(Kind::PredCmd) => got.is_none(),
    };
    invariant!(ok, "rdmsr {:#x} answered {:#x?}, where the model has it {:?} (intel {})", msr, got, kind(msr),
               cpu::host_is_intel());
}

/// A write of `value` to MSR `msr`, held to the model: taken or refused as
/// it says, a refusal leaving the guest's state as it was, a write to one
/// MSR changing no other of its own, and what was taken of the guest's own
/// read back.
fn check_wrmsr(save: &mut Save, own: &mut Own, msr: u32, value: u64) {
    let k = kind(msr);
    let before = *save;
    let own_before = *own;
    let efer_before = before.efer;
    let want = k.map_or(false, |k| takes(k, value, &before));
    let took = policy::wrmsr(save, own, msr, value);
    invariant!(took == want, "wrmsr {:#x} <- {:#x} {}, where the model has it {:?} (intel {}, CR0 {:#x}, EFER {:#x})",
               msr, value, if took { "taken" } else { "refused" }, k, cpu::host_is_intel(), before.cr0, before.efer);
    if !took {
        invariant!(bytes(save) == bytes(&before) && *own == own_before,
                   "wrmsr {:#x} <- {:#x}, refused, changed the guest's state", msr, value);
        return;
    }
    /* What of the guest's own beside its save area the write made: the one
     * MSR's value, or an IBPB more asked for -- and nothing else. */
    let own_want = match k {
        Some(Kind::TscAux) => Own { tsc_aux: value, ..own_before },
        Some(Kind::SpecCtrl) => Own { spec_ctrl: value, ..own_before },
        Some(Kind::PredCmd) => Own { ibpbs: own_before.ibpbs.wrapping_add(u64::from(value != 0)), ..own_before },
        Some(Kind::MtrrDef) | Some(Kind::MtrrFixed) | Some(Kind::MtrrBase) | Some(Kind::MtrrMask) => {
            let mut m = own_before.mtrrs;
            match k {
                Some(Kind::MtrrDef) => m.def_type = value,
                Some(Kind::MtrrFixed) => m.fixed[mtrr_fixed_index(msr)] = value,
                Some(Kind::MtrrBase) => m.base[((msr - 0x200) / 2) as usize] = value,
                Some(Kind::MtrrMask) => m.mask[((msr - 0x200) / 2) as usize] = value,
                _ => unreachable!(),
            }
            Own { mtrrs: m, ..own_before }
        }
        _ => own_before,
    };
    let beside = matches!(k, Some(Kind::TscAux) | Some(Kind::SpecCtrl) | Some(Kind::PredCmd) | Some(Kind::MtrrDef)
        | Some(Kind::MtrrFixed) | Some(Kind::MtrrBase) | Some(Kind::MtrrMask));
    invariant!(*own == own_want && (!beside || bytes(save) == bytes(&before)),
               "wrmsr {:#x} <- {:#x} made the guest's own {:x?} from {:x?}, not {:x?}, or changed its save area", msr,
               value, own, own_before, own_want);
    let read = policy::rdmsr(save, own, msr);
    let back = match k {
        Some(Kind::Own(_)) | Some(Kind::TscAux) | Some(Kind::SpecCtrl) => Some(value),
        Some(Kind::MtrrDef) | Some(Kind::MtrrFixed) | Some(Kind::MtrrBase) | Some(Kind::MtrrMask) => Some(value),
        Some(Kind::PredCmd) => None,
        Some(Kind::Efer) => Some((value & !EFER_LMA) | (efer_before & EFER_LMA)),
        _ => read,
    };
    invariant!(read == back, "wrmsr {:#x} <- {:#x} taken, and it reads back {:#x?}, not {:#x?}", msr, value, read, back);
}

/// A value to write to an MSR of kind `k`: what it holds, a PAT, an address
/// on either side of the canonical hole, a single bit, anything.
fn msr_value(r: &mut Input, k: Option<Kind>) -> u64 {
    match r.u8() % 6 {
        0 => match k {
            Some(Kind::ReadOnly(v)) | Some(Kind::Fixed(v)) => v,
            Some(Kind::MtrrDef) => r.pick(&[0, 0x806, 0x1000, 0x1806, 1, 4, 6, 0x800, 1 << 63]),
            Some(Kind::MtrrFixed) => if r.bool() { 0x0007_0406_0007_0406 } else { r.u64() },
            Some(Kind::MtrrBase) => {
                let a = if r.bool() { r.u64() & mtrr_address_mask() } else { r.u64() };
                (a & !0xFFF) | r.pick(&[0, 1, 4, 5, 6, 7])
            }
            Some(Kind::MtrrMask) => {
                let a = if r.bool() { r.u64() & mtrr_address_mask() } else { r.u64() };
                (a & !0xFFF) | (u64::from(r.bool()) << 11) | u64::from(r.bool())
            }
            Some(Kind::MiscEnable) => misc_enable(),
            Some(Kind::Revision) => if r.bool() { 0 } else { revision() },
            Some(Kind::ArchCapabilities) => cpu::arch_capabilities().unwrap_or(0),
            Some(Kind::Efer) => r.pick(&[EFER_SCE | EFER_LME | EFER_LMA | EFER_NXE, EFER_LME, EFER_SCE | EFER_NXE]),
            Some(Kind::TscAux) => u64::from(r.u32()),
            Some(Kind::SpecCtrl) => promised().0 & r.u64(),
            Some(Kind::PredCmd) => r.pick(&[1, 0, 1 << 7, 0x81]),
            _ => r.value64(),
        },
        1 => if r.bool() { 0x0007_0406_0007_0406 } else { r.u64() & 0x0707_0707_0707_0707 },
        2 => {
            let low = r.u64() & 0x0000_7FFF_FFFF_FFFF;
            match r.u8() % 3 {
                0 => low,
                1 => low | 0xFFFF_8000_0000_0000,
                _ => low | 1 << (47 + r.below(16)),
            }
        }
        3 => 1 << r.below(64),
        _ => r.value64(),
    }
}

/// The policy target: a host an input, the guest's every leaf, what each
/// feature promises, and MSRs named and not, read and written by a guest
/// in long mode with paging on, or before it.
/// The CPU a guest of `shape` is shown, as a migration holds two hosts to it
/// (plans/vm-migration.md, M4): this host's answers alike to themselves,
/// none of them a core's caches; any one changed -- a register, its
/// subleaf, one dropped or one more -- another digest, and named where it
/// differs.
fn check_model(shape: Shape, r: &mut Input) {
    let mut mine = Vec::new();
    model_answers(shape, &mut |a| mine.push(a));
    invariant!(model_differs(shape, &mine).is_none(), "a host's own answers differ from themselves");
    invariant!(mine.iter().all(|a| !matches!(a.leaf, 2 | 4 | 0x8000_0005 | 0x8000_0006 | 0x8000_001D)),
               "a core's caches in the CPU a guest is held to");
    invariant!(mine.windows(2).all(|w| (w[0].leaf, w[0].sub) < (w[1].leaf, w[1].sub) || w[1].sub == MSR_ANSWER),
               "the answers out of their order");
    let digest = model_digest(shape);
    invariant!(model_digest(shape) == digest, "the digest of one host is two");
    if mine.is_empty() {
        return;
    }
    let mut theirs = mine.clone();
    let at = r.below(theirs.len() as u64) as usize;
    match r.below(4) {
        0 => theirs[at].regs[r.below(4) as usize] ^= 1 << r.below(32),
        1 => theirs[at].sub ^= 1,
        2 => {
            theirs.remove(at);
        }
        _ => theirs.push(theirs[at]),
    }
    let differs = model_differs(shape, &theirs);
    invariant!(differs.is_some(), "an answer changed and the two said alike");
    let (there, here) = differs.unwrap_or((None, None));
    let named = match (there, here) {
        (Some(t), Some(h)) => theirs.iter().position(|x| *x == t).is_some_and(|i| i == at || i + 1 == at || at + 1 == i)
            || mine.iter().position(|x| *x == h) == Some(at),
        _ => true,
    };
    invariant!(named, "the difference named is not where the answer changed: at {} said {:?}", at, (there, here));
}

fn scaled_clocks() {
    use crate::x86::tsc::Scale;
    const GUEST: u64 = 2_600_000_000;
    invariant!(Scale::select(2_600_040_000, GUEST, false) == Ok(Scale::ONE), "HPET tolerance");
    invariant!(Scale::select(0, GUEST, true).is_err() && Scale::select(GUEST, 0, true).is_err()
        && Scale::select(1, GUEST, true).is_err(), "invalid TSC accepted");
    let mut saved = u64::MAX - 700;
    for host in [2_000_000_000, 3_000_000_000, 2_600_000_000] {
        let scale = Scale::select(host, GUEST, true).unwrap();
        invariant!(Scale::select(host, GUEST, false).is_ok() == (host == GUEST), "wrong hardware gate");
        let raw = host * 412340;
        let offset = scale.offset_at(raw, saved);
        invariant!(scale.read(raw, offset) == saved, "restored TSC discontinuity");
        let next = scale.read(raw + host, offset);
        invariant!(next.wrapping_sub(saved).abs_diff(GUEST) <= 1, "wrong TSC slope");
        invariant!(scale.deadline(15, 200, GUEST + 200, host).abs_diff(1_000_000_015) <= 1,
                   "APIC deadline used native rate");
        invariant!(scale.deadline(15, 200, 190, host) == 15, "expired TSC deadline");
        let interface = crate::hyperv::Hyperv::new(crate::Vendor::Vmx, saved, GUEST).unwrap();
        invariant!(interface.reference_time(next).abs_diff(10_000_000) <= 1, "wrong Hyper-V reference time");
        invariant!(interface.read(crate::hyperv::MSR_TSC_FREQUENCY, 0, next) == Some(GUEST), "host TSC leaked");
        let s = interface.save();
        let mem = crate::memory::GuestMemory::with_size(0x10000);
        let mut dest = crate::hyperv::Hyperv::new(crate::Vendor::Vmx, 0, host).unwrap();
        dest.restore(&s, GUEST, &mem).unwrap();
        invariant!(dest.reference_time(next) == interface.reference_time(next)
            && dest.reference_page() == interface.reference_page(), "Hyper-V clock changed after restore");
        saved = next;
    }
}

fn server_models() {
    scaled_clocks();
    use crate::model::{Model, Request};
    use crate::place::Simd;
    use crate::x86::xstate::{TILES, ZMM};
    let shape = |req: Request| Shape::cores(2).with_cpu(req.resolve().unwrap());
    let ask = |shape, leaf, sub| policy::cpuid(leaf, sub, &Asker { shape, ..Asker::RESET });
    for (model, signature, simd) in [
        (Model::IvyBridge, 0x306a9, Simd::Legacy),
        (Model::Skylake, 0x50654, Simd::Avx512), (Model::IceLake, 0x606a6, Simd::Avx512),
        (Model::Sapphire, 0x806f4, Simd::Amx), (Model::Milan, 0xa00f11, Simd::Legacy),
        (Model::Genoa, 0xa10f10, Simd::Avx512),
    ] {
        let amd = matches!(model, Model::Milan | Model::Genoa);
        let host = cpu::TILE_HOST ^ u64::from(amd);
        cpu::set_host(host);
        let req = Request { model: Some(model), ..Default::default() };
        let full = shape(req);
        invariant!(policy::check_model(full).is_ok(), "qualified host refused {:?}", model);
        invariant!(full.cpu.simd == simd && policy::signature(full).eax == signature, "wrong CPU {:?}", model);
        let mut brand = Vec::new();
        for leaf in 0x8000_0002..=0x8000_0004 {
            let a = ask(full, leaf, 0);
            for w in [a.eax, a.ebx, a.ecx, a.edx] { brand.extend(w.to_le_bytes()); }
        }
        invariant!(std::str::from_utf8(&brand).unwrap().contains(model.name()), "wrong brand {:?}", model);
        let leaf = ask(full, 7, 0);
        let extra = ask(full, 7, 1);
        let spr = model == Model::Sapphire;
        invariant!((leaf.edx & (1 << 24) != 0) == spr && (leaf.edx & (1 << 23) != 0) == spr,
                   "AMX or FP16 leak {:?}", model);
        invariant!((extra.eax & 32 != 0) == (spr || model == Model::Genoa) && (extra.eax & 16 != 0) == spr,
                   "BF16 or AVX-VNNI leak {:?}", model);
        invariant!((leaf.ecx & (1 << 11) != 0) == !matches!(model, Model::IvyBridge | Model::Milan | Model::Skylake),
                   "wrong VNNI {:?}", model);
        if model == Model::IvyBridge {
            let one = ask(full, 1, 0);
            let d1 = ask(full, 13, 1);
            invariant!(one.ecx & (1 << 12 | 1 << 22) == 0 && one.ecx & (3 << 28) == 3 << 28,
                       "Ivy Bridge exposed FMA or MOVBE, or lost AVX/F16C");
            invariant!(leaf.ebx & !0x22c1 == 0 && leaf.ecx & !0x18 == 0 && extra.eax == 0
                && leaf.edx & (1 << 4 | 1 << 14) == 0 && ask(full, 0x8000_0001, 0).ecx == 1,
                "post-Ivy Bridge instructions leaked");
            invariant!(d1.eax == 1 && d1.ebx == 0, "Ivy Bridge exposed compacted XSAVE");
        }
        let narrow = shape(Request { avx512: Some(false), ..req });
        invariant!(policy::check_model(narrow).is_ok() && narrow.cpu.simd == Simd::Legacy, "narrow {:?}", model);
        invariant!(ask(narrow, 0xd, 0).eax as u64 & (TILES | ZMM) == 0 && ask(narrow, 0x1d, 1).eax == 0
            && ask(narrow, 7, 0).ebx & (1 << 16) == 0 && ask(narrow, 7, 1).eax & 32 == 0, "wide leak {:?}", model);
        invariant!((model_digest(full) == model_digest(narrow)) == (simd == Simd::Legacy), "wrong digest {:?}", model);
        let off = shape(Request { avx2: Some(false), aes: Some(false), sha: Some(false), ..req });
        let leaf = ask(off, 7, 0);
        invariant!(leaf.ebx & ((1 << 5) | (1 << 29)) == 0 && leaf.ecx & (1 << 9) == 0
            && ask(off, 1, 0).ecx & (1 << 25) == 0 && ask(off, 7, 1).eax == 0, "ignored off {:?}", model);
        invariant!(model_digest(off) != model_digest(narrow), "switch missing from digest {:?}", model);
        let placed = Shape::from_parts(2, false, true).with_cpu(full.cpu);
        invariant!(model_digest(full) == model_digest(placed), "placement changed model");
        cpu::set_host(host ^ 1);
        invariant!(policy::check_model(full).is_err(), "cross-vendor model admitted");
    }
    cpu::set_host(cpu::TILE_HOST);
    let narrow = |model| shape(Request { model: Some(model), avx512: Some(false), ..Default::default() });
    invariant!(model_digest(narrow(Model::IceLake)) != model_digest(narrow(Model::Sapphire)),
               "different narrow server models compare equal");
    let no_tiles = shape(Request { model: Some(Model::Sapphire), amx: Some(false), ..Default::default() });
    invariant!(no_tiles.cpu.simd == Simd::Avx512 && ask(no_tiles, 7, 0).edx & (7 << 22 | 1 << 25) == 1 << 23
        && ask(no_tiles, 0xd, 0).eax as u64 & TILES == 0, "tile bits after amx=off");
    let on_newer = model_digest(narrow(Model::IvyBridge));
    let clock = crate::run::clock_scale(narrow(Model::IvyBridge), 2_600_000_000).unwrap();
    invariant!(clock.ticks(1_000_000_000).abs_diff(2_600_000_000) <= 1, "wrong VT-x scale");
    invariant!(crate::run::clock_scale(Shape::cores(2), 2_600_000_000).is_err(), "host profile was scaled");
    let own = Own { tsc_scale: clock, tsc_offset: 123, named: true, ..Default::default() };
    let save = blank_save();
    let raw = cpu::rdtsc() + 1;
    invariant!(policy::rdmsr(&save, &own, 0x10) == Some(clock.read(raw, 123)), "unscaled IA32_TSC");
    invariant!(policy::rdmsr(&save, &own, 0x10a).is_none() && policy::rdmsr(&save, &own, 0x8b) == Some(0),
               "architectural capabilities or microcode leaked");
    let mut answers = Vec::new();
    model_answers(narrow(Model::IvyBridge), &mut |a| answers.push(a));
    let native = model_digest(Shape::cores(2));
    cpu::set_host(cpu::IVY_HOST);
    let ivy = narrow(Model::IvyBridge);
    invariant!(crate::run::clock_scale(ivy, 2_600_000_000).is_err(), "missing VT-x multiplier accepted");
    invariant!(policy::check_model(ivy).is_ok(), "Ivy Bridge refused without later instructions");
    invariant!(model_digest(ivy) == on_newer, "IvyBridge changed on a newer host: {:?}", model_differs(ivy, &answers));
    invariant!(model_digest(Shape::cores(2)) != native, "host profile lost its hardware identity");
    invariant!(ask(ivy, 0, 0).eax == 13 && ask(ivy, 0x15, 0).eax == 0
        && ask(ivy, 13, 0).eax == 7 && ask(ivy, 0x8000_0008, 0).eax == 0x3028, "IvyBridge leaks host shape");
    invariant!(policy::check_model(narrow(Model::Skylake)).is_err(), "Skylake admitted on Ivy Bridge");
    invariant!(model_digest(ivy) != model_digest(Shape::cores(2)), "Ivy Bridge confused with host");
    cpu::set_host(1);
    invariant!(policy::check_model(narrow(Model::IceLake)).is_err(), "missing ISA admitted");
}

fn wide_profiles() {
    server_models();
    use crate::x86::xstate::{Profile, ZMM, TILES, TILEDATA, TILECFG, valid_xcr0};
    cpu::set_host(cpu::TILE_HOST);
    let base = Shape::cores(2);
    let wide = base.with_cpu(crate::model::Cpu { simd: Profile::Avx512, ..crate::model::Cpu::HOST });
    let tiles = base.with_cpu(crate::model::Cpu { simd: Profile::Amx, ..crate::model::Cpu::HOST });
    let ask = |shape, leaf, sub, xcr0| policy::cpuid(leaf, sub, &Asker { shape, xcr0, ..Asker::RESET });
    let enabled = 7 | ZMM | TILES | fp::XCR0_PKRU;
    for (shape, mask, size) in [(wide, 7 | ZMM | fp::XCR0_PKRU, 2696), (tiles, enabled, 11008)] {
        let c = ask(shape, 0xD, 0, 1);
        invariant!(c.eax as u64 == mask && c.ecx == size && c.ebx == 576, "bad wide XSAVE leaf {:?}", (c.eax, c.ebx, c.ecx));
        invariant!(ask(shape, 0xD, 0, mask).ebx == size, "bad enabled size");
        invariant!(ask(shape, 7, 0, 1).ebx & (1 << 16) != 0, "missing AVX512F");
        invariant!(valid_xcr0(mask, mask) && valid_xcr0(1, mask), "valid XCR0 refused");
        for bad in [0, 5, 3 | ZMM, 7 | 32, 7 | 96, 7 | TILEDATA, 7 | TILECFG, 7 | (1 << 60)] {
            invariant!(!valid_xcr0(bad, mask), "bad XCR0 accepted {:#x}", bad);
        }
        let mut leaves = Vec::new();
        model_answers(shape, &mut |a| leaves.push((a.leaf, a.sub)));
        invariant!(leaves.contains(&(7, 2)), "missing speculation subleaf");
        invariant!(leaves.contains(&(0x1D, 1)) == (shape == tiles), "wrong palette in model");
        invariant!(model_digest(shape) != model_digest(base), "legacy receiver accepts wide model");
    }
    invariant!(ask(tiles, 0xD, 1, enabled).ebx == 10752, "bad compacted tile size");
    use crate::x86::xstate::{amx_available, xss_access};
    let d1 = ask(tiles, 0xD, 1, enabled);
    invariant!(d1.eax & 0x1C == 0x1C && d1.ecx == 0 && d1.edx == 0, "XFD requires XSAVES and XGETBV1");
    invariant!(amx_available(d1.eax, true) && !amx_available(d1.eax, false), "VMX must allow XSAVES");
    for feature in [4, 8, 16] {
        invariant!(!amx_available(d1.eax & !feature, true), "incomplete AMX prerequisites");
    }
    for shape in [base, wide] {
        invariant!(ask(shape, 0xD, 1, 7).eax & 0x18 == 0, "XSAVES or XFD outside AMX");
        invariant!(!xss_access(shape.cpu.simd, None) && !xss_access(shape.cpu.simd, Some(0)), "XSS outside AMX");
    }
    invariant!(xss_access(Profile::Amx, None) && xss_access(Profile::Amx, Some(0))
        && !xss_access(Profile::Amx, Some(1)), "only XSS=0 on AMX");
    invariant!(ask(tiles, 0x1D, 1, 1).ecx == 16 && ask(tiles, 0x1E, 0, 1).ebx == 0x4010, "AMX geometry");
    invariant!(ask(wide, 0xD, 18, 1).eax == 0 && ask(wide, 0x1D, 1, 1).eax == 0, "AMX exposed to AVX512");
    invariant!(model_digest(wide) != model_digest(tiles), "AMX fits a narrower receiver");
}

pub fn policy_target(r: &mut Input) {
    static WIDE: std::sync::Once = std::sync::Once::new();
    WIDE.call_once(wide_profiles);
    cpu::set_host(r.u64());
    /* The asking CPU's CR4 -- OSXSAVE on or off, among anything -- and its
     * XCR0: one an XSETBV could have made it, of the components offered,
     * or out of reset. */
    let xcr0 = fp::XCR0_X87
        | (r.pick(&[0, fp::XCR0_SSE, fp::XCR0_SSE | fp::XCR0_AVX, fp::XCR0_PKRU,
                    fp::XCR0_SSE | fp::XCR0_AVX | fp::XCR0_PKRU]) & fp::offered());
    /* Where the guest's CPUs sit: a made-up host's threads, with SMT or
     * not and its caches shared this widely, given to a made-up guest --
     * its CPUs on them in order, now and then anywhere -- or none said. */
    let topo = Topology::of(r.below(2) as u32, r.below(6) as u32);
    let n = 1 + r.below(64) as u32;
    let vcpus: Vec<u32> = (0..n).map(|i| if r.u8() < 232 { i } else { r.below(64) as u32 }).collect();
    let shape = if r.u8() < 32 { Shape::cores(n) } else { Shape::of(&topo, &vcpus) };
    let apic_id = r.below(u64::from(shape.cpus())) as u32;
    let asker = Asker { apic_id, apic: r.bool(), apic_on: r.u8() >= 32, cr4: r.value64(), xcr0, shape,
                        hyperv: r.bool(), hyperv_avic: r.bool() };
    let told = tops(&asker);
    for leaf in (0..=0x30u32).chain(0x4000_0000..=0x4000_0010).chain(0x8000_0000..=0x8000_0030) {
        check_leaf(leaf, r.below(4) as u32, &asker, told);
    }
    for sub in 0..4 {
        check_leaf(0xD, sub, &asker, told);
    }
    check_implied(&asker);
    check_model(shape, r);

    let mut save = blank_save();
    if r.bool() {
        save.cr0 = CR0_PG | 1;
        save.efer = EFER_SCE | EFER_LME | EFER_LMA | EFER_NXE | EFER_SVME;
    }
    let mut own = Own::default();
    for &(msr, _, _) in MSRS {
        check_rdmsr(&save, &own, msr);
    }
    /* A guest cannot unlock VM_CR or even write back its value. */
    check_wrmsr(&mut save, &mut own, 0xC001_0114, 0);
    check_wrmsr(&mut save, &mut own, 0xC001_0114, 0x18);
    check_wrmsr(&mut save, &mut own, 0xC001_0010, 0);
    /* Variable bases and masks have no address bits below bit 12. */
    check_wrmsr(&mut save, &mut own, 0x200, 1 << 8);
    check_wrmsr(&mut save, &mut own, 0x201, 1);
    while let Some(op) = r.op(4) {
        let msr = match op {
            0 => {
                check_leaf(r.u32(), r.u32(), &asker, told);
                continue;
            }
            1 => r.pick(MSRS).0,
            /* Beside one: the MSRs a policy might take for a range. */
            2 => r.pick(MSRS).0.wrapping_add(r.below(9) as u32).wrapping_sub(4),
            _ => r.u32(),
        };
        if r.bool() {
            check_rdmsr(&save, &own, msr);
        } else {
            let value = msr_value(r, kind(msr));
            check_wrmsr(&mut save, &mut own, msr, value);
        }
    }
}
