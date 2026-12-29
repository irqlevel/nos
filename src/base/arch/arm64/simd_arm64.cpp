#include <hal/simd.h>

/* arm64's half of hal/simd.h. The C++ around it is built with
   -mgeneral-regs-only, so its assembler refuses an Advanced SIMD instruction
   until a `.arch_extension simd` says it may have them -- which it says
   only in the asm statement that zeroes the registers. */

namespace hal
{

namespace
{

/* ID_AA64PFR0_EL1's FP and AdvSIMD fields: 0xF where the CPU has neither. */
const ulong PFR0_FP_SHIFT = 16;
const ulong PFR0_ADVSIMD_SHIFT = 20;
const ulong PFR0_FIELD_MASK = 0xF;
const ulong PFR0_NOT_IMPLEMENTED = 0xF;

/* CPACR_EL1.FPEN: 0b11, FP/SIMD trapped at neither EL0 nor EL1. ZEN, SVE's,
   stays as it is: trapped, nothing here using SVE. */
const ulong CPACR_FPEN_SHIFT = 20;
const ulong CPACR_FPEN_MASK = 3UL << CPACR_FPEN_SHIFT;
const ulong CPACR_FPEN_NONE_TRAPPED = 3UL << CPACR_FPEN_SHIFT;

}

u32 simd_setup_cpu()
{
    ulong pfr0;
    asm volatile("mrs %0, id_aa64pfr0_el1" : "=r"(pfr0));
    if (((pfr0 >> PFR0_FP_SHIFT) & PFR0_FIELD_MASK) == PFR0_NOT_IMPLEMENTED ||
        ((pfr0 >> PFR0_ADVSIMD_SHIFT) & PFR0_FIELD_MASK) == PFR0_NOT_IMPLEMENTED)
        return 0;

    /* At EL2 boot.S cleared CPTR_EL2.TFP before the drop to EL1, so this is
       the one trap left between EL1 and the unit. */
    ulong cpacr;
    asm volatile("mrs %0, cpacr_el1" : "=r"(cpacr));
    cpacr = (cpacr & ~CPACR_FPEN_MASK) | CPACR_FPEN_NONE_TRAPPED;
    asm volatile("msr cpacr_el1, %0\n\tisb" : : "r"(cpacr) : "memory");
    return SIMD_NEON;
}

void simd_enter(u32 features)
{
    /* Nothing of a section's state can have changed since the setup: no
       guest runs on this CPU (the EL2 hypervisor is not written yet). */
    (void)features;
}

void simd_leave(u32 features)
{
    if (!(features & SIMD_NEON))
        return;
    asm volatile(
        ".arch_extension simd\n\t"
        "movi v0.16b, #0\n\t"
        "movi v1.16b, #0\n\t"
        "movi v2.16b, #0\n\t"
        "movi v3.16b, #0\n\t"
        "movi v4.16b, #0\n\t"
        "movi v5.16b, #0\n\t"
        "movi v6.16b, #0\n\t"
        "movi v7.16b, #0\n\t"
        "movi v8.16b, #0\n\t"
        "movi v9.16b, #0\n\t"
        "movi v10.16b, #0\n\t"
        "movi v11.16b, #0\n\t"
        "movi v12.16b, #0\n\t"
        "movi v13.16b, #0\n\t"
        "movi v14.16b, #0\n\t"
        "movi v15.16b, #0\n\t"
        "movi v16.16b, #0\n\t"
        "movi v17.16b, #0\n\t"
        "movi v18.16b, #0\n\t"
        "movi v19.16b, #0\n\t"
        "movi v20.16b, #0\n\t"
        "movi v21.16b, #0\n\t"
        "movi v22.16b, #0\n\t"
        "movi v23.16b, #0\n\t"
        "movi v24.16b, #0\n\t"
        "movi v25.16b, #0\n\t"
        "movi v26.16b, #0\n\t"
        "movi v27.16b, #0\n\t"
        "movi v28.16b, #0\n\t"
        "movi v29.16b, #0\n\t"
        "movi v30.16b, #0\n\t"
        "movi v31.16b, #0"
        : : : "memory");
}

SimdLayout simd_layout(SimdProfile profile)
{
    return profile == SimdProfile::Neon && (simd_setup_cpu() & SIMD_NEON)
        ? SimdLayout{32 * 16 + 2 * sizeof(ulong), {}} : SimdLayout{};
}

void simd_init(void*) {} // FPCR and FPSR reset to zero in the zeroed image.

__attribute__((noinline)) void simd_save(SimdProfile, void* area)
{
    ulong control, status;
    asm volatile(
        ".arch_extension simd\n\t"
        "stp q0, q1, [%2, #0]\n\t"
        "stp q2, q3, [%2, #32]\n\t"
        "stp q4, q5, [%2, #64]\n\t"
        "stp q6, q7, [%2, #96]\n\t"
        "stp q8, q9, [%2, #128]\n\t"
        "stp q10, q11, [%2, #160]\n\t"
        "stp q12, q13, [%2, #192]\n\t"
        "stp q14, q15, [%2, #224]\n\t"
        "stp q16, q17, [%2, #256]\n\t"
        "stp q18, q19, [%2, #288]\n\t"
        "stp q20, q21, [%2, #320]\n\t"
        "stp q22, q23, [%2, #352]\n\t"
        "stp q24, q25, [%2, #384]\n\t"
        "stp q26, q27, [%2, #416]\n\t"
        "stp q28, q29, [%2, #448]\n\t"
        "stp q30, q31, [%2, #480]\n\t"
        "mrs %0, fpcr\n\tmrs %1, fpsr\n\t"
        "str %0, [%2, #512]\n\tstr %1, [%2, #520]"
        : "=&r"(control), "=&r"(status) : "r"(area) : "memory");
}

__attribute__((noinline)) void simd_restore(SimdProfile, const void* area)
{
    ulong control, status;
    asm volatile(
        ".arch_extension simd\n\t"
        "ldp q0, q1, [%2, #0]\n\t"
        "ldp q2, q3, [%2, #32]\n\t"
        "ldp q4, q5, [%2, #64]\n\t"
        "ldp q6, q7, [%2, #96]\n\t"
        "ldp q8, q9, [%2, #128]\n\t"
        "ldp q10, q11, [%2, #160]\n\t"
        "ldp q12, q13, [%2, #192]\n\t"
        "ldp q14, q15, [%2, #224]\n\t"
        "ldp q16, q17, [%2, #256]\n\t"
        "ldp q18, q19, [%2, #288]\n\t"
        "ldp q20, q21, [%2, #320]\n\t"
        "ldp q22, q23, [%2, #352]\n\t"
        "ldp q24, q25, [%2, #384]\n\t"
        "ldp q26, q27, [%2, #416]\n\t"
        "ldp q28, q29, [%2, #448]\n\t"
        "ldp q30, q31, [%2, #480]\n\t"
        "ldr %0, [%2, #512]\n\tldr %1, [%2, #520]\n\t"
        "msr fpcr, %0\n\tmsr fpsr, %1"
        : "=&r"(control), "=&r"(status) : "r"(area) : "memory");
}

void simd_reset(SimdProfile)
{
    simd_leave(SIMD_NEON);
    asm volatile("msr fpcr, xzr\n\tmsr fpsr, xzr" : : : "memory");
}

__attribute__((noinline)) u32 simd_dot(const s16* left, const s16* right)
{
    u32 result;
    asm volatile(
        ".arch_extension simd\n\t"
        "ldp q0, q1, [%1]\n\tldp q2, q3, [%2]\n\t"
        "smull v4.4s, v0.4h, v2.4h\n\tsmlal2 v4.4s, v0.8h, v2.8h\n\t"
        "smlal v4.4s, v1.4h, v3.4h\n\tsmlal2 v4.4s, v1.8h, v3.8h\n\t"
        "addv s4, v4.4s\n\tumov %w0, v4.s[0]"
        : "=r"(result) : "r"(left), "r"(right) : "memory");
    return result;
}

bool simd_pattern(SimdProfile profile, void* scratch, u8 pattern, bool load)
{
    auto* bytes = static_cast<u8*>(scratch);
    if (!load)
        simd_save(profile, scratch);
    for (ulong i = 0; i < 528; i++)
    {
        // Different FPCR rounding modes and FPSR cumulative flags.
        const u8 flag = pattern == 0 ? 0 : pattern == 0x55 ? 1 : 2;
        const u8 expected = i < 512 ? pattern : i == 514 ? (u8)(flag << 6) : i == 520 ? flag : 0;
        if (load)
            bytes[i] = expected;
        else if (bytes[i] != expected)
            return false;
    }
    if (load)
        simd_restore(profile, scratch);
    return true;
}

u64 simd_acquire_tiles() { return 0; }
void simd_release_tiles(u64) {}

}
