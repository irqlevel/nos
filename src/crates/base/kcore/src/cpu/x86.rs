//! CPUID queries used at boot and when placing guest CPUs.
use core::arch::x86_64::{CpuidResult, __cpuid, __cpuid_count};

/// CPUID leaf `leaf`, or None when the CPU does not have that leaf.
///
/// The check is the point. CPUID answers a leaf past its own maximum with
/// whatever the highest leaf it does have returns, so an unchecked read of
/// `0x8000_000A` on a CPU that stops at `0x8000_0008` reports a feature
/// bitmap that is really a cache descriptor -- a "yes" from a CPU that never
/// heard the question.
pub fn cpuid(leaf: u32) -> Option<CpuidResult> {
    /* Leaf 0 gives the top of the basic range, leaf 0x8000_0000 the top of
     * the extended one -- and on a CPU with no extended leaves at all it
     * answers with a number below 0x8000_0000, so the same comparison
     * covers that too. */
    let base = if leaf >= 0x8000_0000 { 0x8000_0000 } else { 0 };
    /* Leaf 0 and leaf 0x8000_0000 exist on every CPU this kernel runs on --
     * CPUID itself is checked for at boot. */
    let max = __cpuid(base).eax;
    if leaf > max || max < base {
        return None;
    }
    Some(__cpuid(leaf))
}

/// CPUID leaf `leaf`, subleaf `sub`, or None when the CPU does not have the
/// leaf -- as [`cpuid`], for the leaves ECX selects a part of.
pub fn cpuid_count(leaf: u32, sub: u32) -> Option<CpuidResult> {
    cpuid(leaf)?;
    Some(__cpuid_count(leaf, sub))
}

const LEAF_EXT_FEATURES: u32 = 0x8000_0001;
const TOPOEXT: u32 = 1 << 22;

/// A high extended maximum alone does not advertise these leaves.
/// A virtual CPU can even return plausible data with TOPOEXT clear.
fn topoext() -> bool {
    cpuid_count(LEAF_EXT_FEATURES, 0).is_some_and(|r| r.ecx & TOPOEXT != 0)
}

/// Intel's deterministic cache parameters.
const LEAF_CACHE: u32 = 4;
/// The x2APIC topology leaf: subleaf 0 is the SMT level.
const LEAF_TOPOLOGY: u32 = 0xB;
/// AMD's deterministic cache parameters, in leaf 4's format.
const LEAF_AMD_CACHE: u32 = 0x8000_001D;
/// AMD's extended APIC ID leaf: EBX[15:8] is threads per core less one.
const LEAF_AMD_APIC_ID: u32 = 0x8000_001E;

const TOPOLOGY_SHIFT_MASK: u32 = 0x1F;
const TOPOLOGY_LEVEL_SHIFT: u32 = 8;
const TOPOLOGY_LEVEL_MASK: u32 = 0xFF;
const TOPOLOGY_LEVEL_SMT: u32 = 1;
const AMD_THREADS_SHIFT: u32 = 8;
const AMD_THREADS_MASK: u32 = 0xFF;
const CACHE_TYPE_MASK: u32 = 0x1F;
const CACHE_LEVEL_SHIFT: u32 = 5;
const CACHE_LEVEL_MASK: u32 = 0x7;
const CACHE_SHARING_SHIFT: u32 = 14;
const CACHE_SHARING_MASK: u32 = 0xFFF;
/// More subleaves than any CPU has caches.
const CACHE_SUBLEAVES: u32 = 16;
/// The bits a count of `n` IDs takes: 0 for one.
fn width(n: u32) -> u32 {
    match n {
        0 | 1 => 0,
        n => u32::BITS - (n - 1).leading_zeros(),
    }
}

/// The SMT level's width: the topology leaf's, or AMD's threads per core.
pub fn smt_shift() -> u32 {
    if let Some(r) = cpuid_count(LEAF_TOPOLOGY, 0) {
        let level = (r.ecx >> TOPOLOGY_LEVEL_SHIFT) & TOPOLOGY_LEVEL_MASK;
        if r.ebx != 0 && level == TOPOLOGY_LEVEL_SMT {
            return r.eax & TOPOLOGY_SHIFT_MASK;
        }
    }
    if topoext() {
        if let Some(r) = cpuid_count(LEAF_AMD_APIC_ID, 0) {
            return width(((r.ebx >> AMD_THREADS_SHIFT) & AMD_THREADS_MASK) + 1);
        }
    }
    0
}

/// Bit widths of the APIC IDs sharing L3 and the last level. A missing
/// cache has width 32. The scheduler skips that level, while the guest
/// placement code treats an unknown last level as one pool.
pub fn cache_shifts() -> (u32, u32) {
    let source = if topoext()
        && cpuid_count(LEAF_AMD_CACHE, 0).is_some_and(|r| r.eax & CACHE_TYPE_MASK != 0)
    {
        LEAF_AMD_CACHE
    } else {
        LEAF_CACHE
    };
    let (mut level, mut l3, mut last) = (0, u32::BITS, u32::BITS);
    for sub in 0..CACHE_SUBLEAVES {
        let Some(r) = cpuid_count(source, sub) else { break };
        if r.eax & CACHE_TYPE_MASK == 0 {
            break;
        }
        let this = (r.eax >> CACHE_LEVEL_SHIFT) & CACHE_LEVEL_MASK;
        let shift = width(((r.eax >> CACHE_SHARING_SHIFT) & CACHE_SHARING_MASK) + 1);
        if this == 3 {
            l3 = shift;
        }
        if this >= level {
            level = this;
            last = shift;
        }
    }
    (l3, last)
}
