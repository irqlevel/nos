#include <hal/simd.h>
#include <lib/stdlib.h>
#include "asm.h"
#include "cpuid.h"

/* x86-64's half of hal/simd.h. The C++ around it is built without SSE, but
   the assembler takes the instructions in an asm statement all the same --
   the compiler itself just never picks one. */

namespace hal
{

namespace
{

const ulong CR0_MP = 1UL << 1;
const ulong CR0_EM = 1UL << 2;
const ulong CR0_TS = 1UL << 3;
const ulong CR4_OSFXSR = 1UL << 9;
const ulong CR4_OSXMMEXCPT = 1UL << 10;
const ulong CR4_OSXSAVE = 1UL << 18;

/* XCR0's components: the x87's -- always on -- SSE's XMM registers and
   MXCSR, AVX's upper halves of the YMM registers. The larger
   components belong to opt-in workers and guests. */
const u64 XCR0_X87 = 1ULL << 0;
const u64 XCR0_SSE = 1ULL << 1;
const u64 XCR0_AVX = 1ULL << 2;
const u64 XCR0_SECTION = XCR0_X87 | XCR0_SSE | XCR0_AVX;

const u32 LEAF_MAX = 0;
const u32 LEAF_FEATURES = 1;
const u32 LEAF_STRUCTURED = 7;
const u32 LEAF_XSAVE = 0xD;
const u32 FEATURES_EDX_SSE2 = 1U << 26;
const u32 FEATURES_ECX_SSSE3 = 1U << 9;
const u32 FEATURES_ECX_XSAVE = 1U << 26;
const u32 FEATURES_ECX_AVX = 1U << 28;
const u32 STRUCTURED_EBX_AVX2 = 1U << 5;

void write_cr0(ulong value)
{
    asm volatile("mov %0, %%cr0" : : "r"(value) : "memory");
}

void write_cr4(ulong value)
{
    asm volatile("mov %0, %%cr4" : : "r"(value) : "memory");
}

/* XCR0, by XGETBV: CR4.OSXSAVE is set, or it is a #UD. Under a hypervisor
   no exit, where XSETBV always is one. */
u64 read_xcr0()
{
    u32 lo, hi;
    asm volatile("xgetbv" : "=a"(lo), "=d"(hi) : "c"(0));
    return ((u64)hi << 32) | lo;
}

void write_xcr0(u64 value)
{
    asm volatile("xsetbv" : : "a"((u32)value), "d"((u32)(value >> 32)), "c"(0) : "memory");
}

}

u32 simd_setup_cpu()
{
    CpuidResult features = cpuid(LEAF_FEATURES);
    /* Every x86-64 CPU has SSE2; a CPUID that says otherwise is one not to
       trust with the rest either. */
    if (!(features.edx & FEATURES_EDX_SSE2))
        return 0;

    /* SDM 13.1.3: CR0.EM clear, or an SSE instruction is a #UD; CR0.MP set;
       CR0.TS clear, or it is a #NM -- nothing in this kernel sets it. */
    write_cr0((get_cr0() & ~(CR0_EM | CR0_TS)) | CR0_MP);
    write_cr4(get_cr4() | CR4_OSFXSR | CR4_OSXMMEXCPT);
    u32 usable = SIMD_SSE2;
    if (features.ecx & FEATURES_ECX_SSSE3)
        usable |= SIMD_SSSE3;

    /* AVX where the CPU has it and XSAVE's components take it: OSXSAVE, and
       XCR0 the x87, SSE and AVX. AVX2 is an extension of AVX's instructions
       over the same registers, nothing more to turn on. */
    if ((features.ecx & FEATURES_ECX_XSAVE) && (features.ecx & FEATURES_ECX_AVX) &&
        cpuid(LEAF_MAX).eax >= LEAF_XSAVE &&
        (cpuid(LEAF_XSAVE, 0).eax & XCR0_SECTION) == XCR0_SECTION)
    {
        write_cr4(get_cr4() | CR4_OSXSAVE);
        write_xcr0(read_xcr0() | XCR0_SECTION);
        usable |= SIMD_AVX;
        if (cpuid(LEAF_STRUCTURED, 0).ebx & STRUCTURED_EBX_AVX2)
            usable |= SIMD_AVX2;
    }
    return usable;
}

void simd_enter(u32 features)
{
    if (!(features & SIMD_AVX))
        return;
    /* A guest's XCR0 -- what hv left the CPU with after its last exit here
       -- can be without AVX, and then a VEX instruction is a #UD. Its next
       entry makes XCR0 its own again whatever this leaves. */
    u64 xcr0 = read_xcr0();
    if ((xcr0 & XCR0_SECTION) != XCR0_SECTION)
        write_xcr0(xcr0 | XCR0_SECTION);
}

void simd_leave(u32 features)
{
    if (features & SIMD_AVX)
    {
        /* All sixteen YMM registers, upper halves too: and so nothing of
           AVX's state is left dirty for the SSE code of whatever runs on
           this CPU next -- a guest's -- to pay a transition for. */
        asm volatile("vzeroall" : : : "memory");
        return;
    }
    if (!(features & SIMD_SSE2))
        return;
    asm volatile(
        "pxor %%xmm0, %%xmm0\n\t"
        "pxor %%xmm1, %%xmm1\n\t"
        "pxor %%xmm2, %%xmm2\n\t"
        "pxor %%xmm3, %%xmm3\n\t"
        "pxor %%xmm4, %%xmm4\n\t"
        "pxor %%xmm5, %%xmm5\n\t"
        "pxor %%xmm6, %%xmm6\n\t"
        "pxor %%xmm7, %%xmm7\n\t"
        "pxor %%xmm8, %%xmm8\n\t"
        "pxor %%xmm9, %%xmm9\n\t"
        "pxor %%xmm10, %%xmm10\n\t"
        "pxor %%xmm11, %%xmm11\n\t"
        "pxor %%xmm12, %%xmm12\n\t"
        "pxor %%xmm13, %%xmm13\n\t"
        "pxor %%xmm14, %%xmm14\n\t"
        "pxor %%xmm15, %%xmm15"
        : : : "memory");
}

namespace
{
constexpr u32 AVX512_MASK = 7U << 5;
constexpr u32 TILES = 3U << 17;
constexpr u32 MSR_XFD = 0x1C4;
constexpr u32 XFD_SUPPORTED = 1U << 4;
constexpr u32 AVX512F = 1U << 16;
constexpr u32 AMX = (1U << 22) | (1U << 24) | (1U << 25); // BF16, TILE, INT8
constexpr u32 MAX_AREA = 16384;
constexpr u32 AVX_BYTES = 832;
constexpr u32 MXCSR_AT = 24;
constexpr u32 MXCSR_DEFAULT = 0x1F80;

u32 components(SimdProfile profile)
{
    if (profile == SimdProfile::Avx2)
        return XCR0_SECTION;
    return XCR0_SECTION | AVX512_MASK | (profile == SimdProfile::Amx ? TILES : 0U);
}

/* XRSTOR with a clear XSTATE_BV initializes each requested component.
   In standard format MXCSR is still read from the legacy region. */
struct alignas(64) Reset
{
    u8 before[MXCSR_AT];
    u32 mxcsr;
    u8 rest[MAX_AREA - MXCSR_AT - sizeof(u32)];
};
constexpr Reset CLEAN = {{}, MXCSR_DEFAULT, {}};

void restore(u32 mask, const void* area)
{
    asm volatile("xrstor64 (%0)" : : "r"(area), "a"(mask), "d"(0) : "memory");
}

/* Retain every register that policy.rs reads from structured subleaves.
   A different last subleaf can hide a feature even when all data is zero. */
constexpr void structured_caps(SimdLayout& layout, CpuidResult root, CpuidResult one, CpuidResult two)
{
    auto& caps = layout.capabilities;
    caps[0] = root.ebx;
    caps[1] = root.ecx;
    caps[2] = root.edx;
    caps[3] = one.eax;
    caps[15] = root.eax;
    caps[16] = one.edx;
    caps[17] = two.edx;
}

constexpr SimdLayout test_caps(u32 last, u32 edx1, u32 edx2)
{
    SimdLayout layout{};
    structured_caps(layout, {last, 0, 0, 0}, {0, 0, 0, edx1}, {0, 0, 0, edx2});
    return layout;
}
static_assert(test_caps(2, 0, 0) != test_caps(1, 0, 0));
static_assert(test_caps(2, 0, 0) != test_caps(2, 1U << 4, 0));
static_assert(test_caps(2, 0, 0) != test_caps(2, 0, 1U << 5));
}

/* Check standard-format offsets on this CPU. Gaps (e.g. MPX) are
   permitted. Keep the actual offsets in the placement comparison. */
SimdLayout simd_layout(SimdProfile profile)
{
    if (profile != SimdProfile::Avx2 && profile != SimdProfile::Avx512 && profile != SimdProfile::Amx)
        return {};
    if (!(get_cr4() & CR4_OSXSAVE) || cpuid(LEAF_MAX).eax < LEAF_XSAVE)
        return {};
    const auto flags = cpuid(LEAF_STRUCTURED);
    const u32 mask = components(profile);
    const auto avx = cpuid(LEAF_XSAVE, 2);
    if ((cpuid(LEAF_XSAVE).eax & mask) != mask || !(flags.ebx & STRUCTURED_EBX_AVX2)
        || !(cpuid(LEAF_FEATURES).ecx & FEATURES_ECX_AVX) || (avx.ecx & 1) || avx.ebx != 576 || avx.eax != 256)
        return {};
    SimdLayout layout{AVX_BYTES, {}};
    if (profile == SimdProfile::Avx2)
        return layout;
#ifndef NOS_AVX512
    return {};
#endif
#ifndef NOS_AMX
    if (profile == SimdProfile::Amx)
        return {};
#endif
    if (!(flags.ebx & AVX512F))
        return {};
    if (profile == SimdProfile::Amx)
    {
        if ((flags.edx & AMX) != AMX || cpuid(LEAF_MAX).eax < 0x1E
            || !(cpuid(LEAF_XSAVE, 1).eax & XFD_SUPPORTED)
            || !(cpuid(LEAF_XSAVE, 18).ecx & 4) || cpuid(0x1D).eax < 1)
            return {};
        const auto tmul = cpuid(0x1E).ebx;
        if ((tmul & 255) < 16 || ((tmul >> 8) & 0xFFFF) < 64)
            return {};
        const auto palette = cpuid(0x1D, 1);
        if (palette.eax != (1024U << 16 | 8192) || palette.ebx != (8U << 16 | 64)
            || (palette.ecx & 0xFFFF) != 16)
            return {};
    }
    constexpr u32 IDS[] = {5, 6, 7, 17, 18};
    constexpr u32 SIZES[] = {64, 512, 1024, 64, 8192};
    for (ulong i = 0; i < stdlib::array_size(IDS); i++)
    {
        if (!(mask & (1U << IDS[i])))
            continue;
        const auto part = cpuid(LEAF_XSAVE, IDS[i]);
        if (part.eax != SIZES[i] || part.ebx < layout.bytes || part.ebx > MAX_AREA - SIZES[i]
            || (part.ebx & 63) || (part.ecx & 1))
            return {};
        layout.offsets[i] = part.ebx;
        layout.bytes = part.ebx + part.eax;
    }
    // PKRU, if exposed, must not overlap a component in the standard image.
    if (cpuid(LEAF_XSAVE).eax & (1U << 9))
    {
        const auto pkru = cpuid(LEAF_XSAVE, 9);
        if (pkru.eax != 8 || pkru.ebx < layout.offsets[2] + SIZES[2] || pkru.ebx > MAX_AREA - 8
            || (pkru.ecx & 1) || (layout.offsets[3] && pkru.ebx + 8 > layout.offsets[3]))
            return {};
        layout.capabilities[14] = pkru.ecx;
    }
    auto& caps = layout.capabilities;
    structured_caps(layout, flags, flags.eax >= 1 ? cpuid(LEAF_STRUCTURED, 1) : CpuidResult{},
        flags.eax >= 2 ? cpuid(LEAF_STRUCTURED, 2) : CpuidResult{});
    caps[4] = cpuid(LEAF_XSAVE, 1).eax;
    caps[5] = cpuid(LEAF_XSAVE, 9).ebx;
    caps[6] = cpuid(LEAF_FEATURES).ecx;
    caps[7] = cpuid(LEAF_XSAVE).eax;
    for (ulong i = 0; i < stdlib::array_size(IDS); i++)
        if (layout.offsets[i])
            caps[8 + i] = cpuid(LEAF_XSAVE, IDS[i]).ecx;
    if (profile == SimdProfile::Amx)
        caps[13] = cpuid(0x1E).ebx;
    return layout;
}

u64 simd_acquire_tiles()
{
    u64 saved = read_msr(MSR_XFD);
    if (saved)
        write_msr(MSR_XFD, 0);
    return saved;
}

void simd_release_tiles(u64 saved)
{
    if (saved)
        write_msr(MSR_XFD, saved);
}

void simd_init(void* area)
{
    __builtin_memcpy(static_cast<u8*>(area) + MXCSR_AT, &MXCSR_DEFAULT, sizeof(MXCSR_DEFAULT));
}

void simd_save(SimdProfile profile, void* area)
{
    asm volatile("xsave64 (%0)" : : "r"(area), "a"(components(profile)), "d"(0) : "memory");
}

void simd_restore(SimdProfile profile, const void* area)
{
    u32 mask = components(profile);
    if (read_xcr0() != mask)
        write_xcr0(mask);
    restore(mask, area);
}

void simd_reset(SimdProfile profile)
{
    restore(components(profile), &CLEAN);
    if (profile != SimdProfile::Avx2)
        write_xcr0(XCR0_SECTION);
}

__attribute__((noinline)) u32 simd_dot(const s16* left, const s16* right)
{
    u32 result;
    asm volatile(
        "vmovdqu (%1), %%ymm0\n\tvpmaddwd (%2), %%ymm0, %%ymm1\n\t"
        "vextracti128 $1, %%ymm1, %%xmm0\n\tvpaddd %%xmm1, %%xmm0, %%xmm0\n\t"
        "vphaddd %%xmm0, %%xmm0, %%xmm0\n\tvphaddd %%xmm0, %%xmm0, %%xmm0\n\t"
        "vmovd %%xmm0, %0"
        : "=r"(result) : "r"(left), "r"(right) : "memory");
    return result;
}

/* One row from each matrix. VPMOVSXWD and VPMULLD use AVX512F
   alone. The horizontal sum uses the profile's AVX2 baseline. */
__attribute__((noinline)) u32 simd_dot512(const s16* left, const s16* right)
{
    u32 result;
    asm volatile(
        "vpmovsxwd (%1), %%zmm0\n\tvpmovsxwd (%2), %%zmm1\n\t"
        "vpmulld %%zmm1, %%zmm0, %%zmm0\n\t"
        "vextracti64x4 $1, %%zmm0, %%ymm1\n\tvpaddd %%ymm1, %%ymm0, %%ymm0\n\t"
        "vextracti128 $1, %%ymm0, %%xmm1\n\tvpaddd %%xmm1, %%xmm0, %%xmm0\n\t"
        "vphaddd %%xmm0, %%xmm0, %%xmm0\n\tvphaddd %%xmm0, %%xmm0, %%xmm0\n\t"
        "vmovd %%xmm0, %0"
        : "=r"(result) : "r"(left), "r"(right) : "memory");
    return result;
}

/* Signed 16x64 by 64x16. Right-hand columns are packed in groups of
   four bytes per dword. All three tiles have 16 rows of 64 bytes. */
__attribute__((noinline)) void simd_matmul(const s8* left, const s8* right, s32* result)
{
    alignas(64) u8 cfg[64] = {};
    cfg[0] = 1;
    for (ulong i = 0; i < 3; i++)
    {
        cfg[16 + i * 2] = 64;
        cfg[48 + i] = 16;
    }
    asm volatile(
        "ldtilecfg (%0)\n\ttilezero %%tmm0\n\t"
        "tileloadd (%1,%4), %%tmm1\n\ttileloadd (%2,%4), %%tmm2\n\t"
        "tdpbssd %%tmm2, %%tmm1, %%tmm0\n\ttilestored %%tmm0, (%3,%4)\n\ttilerelease"
        : : "r"(cfg), "r"(left), "r"(right), "r"(result), "r"(64UL) : "memory");
}

bool simd_pattern(SimdProfile profile, void* scratch, u8 pattern, bool load)
{
    auto* bytes = static_cast<u8*>(scratch);
    const auto layout = simd_layout(profile);
    stdlib::mem_set(bytes, 0, layout.bytes);
    const u32 mxcsr = MXCSR_DEFAULT | (pattern == 0 ? 0U : pattern == 0x55 ? 0x2001U : 0x4002U);
    const u16 fcw = pattern == 0 ? 0x037F : pattern == 0x55 ? 0x077F : 0x0B7F;
    if (load)
    {
        const u64 mask = components(profile);
        __builtin_memcpy(bytes + 512, &mask, sizeof(mask));
        __builtin_memcpy(bytes + MXCSR_AT, &mxcsr, sizeof(mxcsr));
        __builtin_memcpy(bytes, &fcw, sizeof(fcw));
        stdlib::mem_set(bytes + 160, pattern, 256);
        stdlib::mem_set(bytes + 576, pattern, 256);
        if (profile != SimdProfile::Avx2)
        {
            stdlib::mem_set(bytes + layout.offsets[0], pattern, 64);
            stdlib::mem_set(bytes + layout.offsets[1], pattern, 512);
            stdlib::mem_set(bytes + layout.offsets[2], pattern, 1024);
        }
        if (profile == SimdProfile::Amx)
        {
            u8* cfg = bytes + layout.offsets[3];
            cfg[0] = 1;
            for (ulong i = 0; i < 8; i++)
            {
                cfg[16 + i * 2] = 64;
                cfg[48 + i] = 16;
            }
            stdlib::mem_set(bytes + layout.offsets[4], pattern, 8192);
        }
        simd_restore(profile, scratch);
        return true;
    }
    simd_save(profile, scratch);
    // CPUs may omit clean x87 state from the image. A set XSTATE_BV
    // bit or a non-default control word requires a real comparison.
    if ((pattern || (bytes[512] & 1)) && stdlib::mem_cmp(bytes, &fcw, sizeof(fcw)))
        return false;
    if (stdlib::mem_cmp(bytes + MXCSR_AT, &mxcsr, sizeof(mxcsr)))
        return false;
    for (ulong i = 0; i < 256; i++)
        if (bytes[160 + i] != pattern || bytes[576 + i] != pattern)
            return false;
    if (profile != SimdProfile::Avx2)
    {
        constexpr u32 LENGTH[] = {64, 512, 1024};
        for (ulong j = 0; j < stdlib::array_size(LENGTH); j++)
            for (ulong i = 0; i < LENGTH[j]; i++)
                if (bytes[layout.offsets[j] + i] != pattern)
                    return false;
    }
    if (profile == SimdProfile::Amx)
    {
        if (bytes[layout.offsets[3]] != (pattern ? 1 : 0))
            return false;
        for (ulong i = 0; i < 8192; i++)
            if (bytes[layout.offsets[4] + i] != pattern)
                return false;
    }
    return true;
}

}
