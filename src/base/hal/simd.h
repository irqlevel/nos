#pragma once

#include <include/types.h>

/* The vector unit -- x86-64's SSE and AVX registers, arm64's FP/SIMD ones --
   for the kernel's SIMD sections (kernel/simd.h), and opt-in workers: the
   C++ is built without it (-mno-sse -mno-80387, -mgeneral-regs-only) and the
   Rust is soft-float. Only reviewed assembly touches these registers.
   Backends in
   arch/x86_64/simd_x86.cpp and arch/arm64/simd_arm64.cpp. */

namespace hal
{

/* What a section may use, as bits -- the values kcore::simd has: on x86-64
   SSE2, SSSE3, AVX and AVX2; on arm64 Advanced SIMD (NEON). */
static const u32 SIMD_SSE2 = 1U << 0;
static const u32 SIMD_SSSE3 = 1U << 1;
static const u32 SIMD_AVX = 1U << 2;
static const u32 SIMD_AVX2 = 1U << 3;
static const u32 SIMD_NEON = 1U << 4;

/* Turn the unit on for the CPU this runs on, early in its bring-up and
   before anything can open a section there; what a section may use on it,
   0 for nothing. x86-64: CR0.EM and TS clear and CR0.MP set, CR4.OSFXSR and
   OSXMMEXCPT, and where the CPU has XSAVE and AVX, CR4.OSXSAVE with XCR0 the
   x87, SSE and AVX. arm64: CPACR_EL1.FPEN, the unit's instructions no
   longer trapped at EL1. */
u32 simd_setup_cpu();

/* At a section's start, preemption off: what `features` -- what
   simd_setup_cpu answered every CPU -- needs of the CPU's state put back.
   x86-64: XCR0 has SSE and AVX again where a guest's entry left it
   without -- hv makes XCR0 its guest's for the length of its run, and
   leaves it so. arm64: nothing. */
void simd_enter(u32 features);

/* At a section's end: every vector register zeroed, so that nothing a
   section computed -- a key's words among it -- stays behind in them. */
void simd_leave(u32 features);

/* A task profile, also the spawn ABI. A feature bit describes instructions,
   a profile describes a whole switched register file. */
enum class SimdProfile : u32 { Avx2 = 1, Neon, Avx512, Amx, Count };
struct SimdLayout
{
    u32 bytes;
    u32 offsets[5]; // components 5, 6, 7, 17 and 18 in standard XSAVE
    // Conservative equality for wide VM profiles on heterogeneous hosts.
    u32 capabilities[16] = {};
    bool operator==(const SimdLayout& other) const = default;
};

SimdLayout simd_layout(SimdProfile profile);
void simd_init(void* area);
void simd_save(SimdProfile profile, void* area);
void simd_restore(SimdProfile profile, const void* area);
void simd_reset(SimdProfile profile);
u64 simd_acquire_tiles();
void simd_release_tiles(u64 saved);
// Pairwise multiply-add of two rows of sixteen i16 values, modulo 2^32.
u32 simd_dot(const s16* left, const s16* right);
#ifdef __x86_64__
u32 simd_dot512(const s16* left, const s16* right);
void simd_matmul(const s8* left, const s8* right, s32* result);
#endif
// Boot probe. A zero pattern checks clean first use.
bool simd_pattern(SimdProfile profile, void* scratch, u8 pattern, bool load);

}
