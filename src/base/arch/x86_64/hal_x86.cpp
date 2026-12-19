#include <hal/console.h>
#include <hal/power.h>
#include <hal/cpu.h>
#include <hal/mmu.h>
#include <hal/module.h>
#include <hal/pmu.h>
#include <hal/irqchip.h>
#include <arch/x86_64/pmu.h>

#include <arch/x86_64/asm.h>
#include <arch/x86_64/cpuid.h>

#include <arch/x86_64/context.h>
#include <arch/x86_64/tsc.h>
#include <lib/stdlib.h>
#include <lib/printer.h>

#include <kernel/klog.h>
#include <kernel/parameters.h>
#include <kernel/elf.h>
#include <drivers/serial.h>
#include <drivers/screen.h>
#include <drivers/acpi.h>

namespace hal
{

void enable_wx_support()
{
    /* EFER (MSR 0xC0000080) bit 11 = NXE: honor the NX bit in PTEs. */
    static const u32 EFER_MSR = 0xC0000080;
    static const u64 EFER_NXE = 1ULL << 11;
    /* CPUID 0x80000001 EDX bit 20: the CPU has NX. Every x86-64 one does,
       unless firmware turned it off ("Execute Disable" in its setup) -- and
       then the write of EFER.NXE below is a #GP, here before there is an
       IDT to take it: a reset with nothing said. Said instead. */
    static const u32 LEAF_EXT_MAX = 0x80000000;
    static const u32 LEAF_EXT_FEATURES = 0x80000001;
    static const u32 EXT_FEATURES_EDX_NX = 1U << 20;
    if (cpuid(LEAF_EXT_MAX).eax < LEAF_EXT_FEATURES || !(cpuid(LEAF_EXT_FEATURES).edx & EXT_FEATURES_EDX_NX))
        PANIC("this CPU has no NX (CPUID 0x80000001 EDX bit 20), and the kernel's mappings need it: "
            "turn execute-disable on in the firmware's setup");

    u64 efer = read_msr(EFER_MSR);
    if (!(efer & EFER_NXE))
        write_msr(EFER_MSR, efer | EFER_NXE);

    /* CR0.WP (bit 16): without it, ring-0 writes ignore the read-only PTE
       bit, so the kernel could still write .text. Enforce it for W^X. */
    asm volatile(
        "mov %%cr0, %%rax\n\t"
        "or $0x10000, %%rax\n\t"
        "mov %%rax, %%cr0\n\t"
        ::: "rax", "memory");
}

namespace
{

/* Set once setup_memory_types() has programmed the PAT; every CPU writes the
   same value, so the racy stores are benign. */
bool write_combining_ready;

bool cpu_has_pat()
{
    /* CPUID.01H:EDX[16] = PAT */
    u32 eax, ebx, ecx, edx;

    asm volatile("cpuid"
        : "=a"(eax), "=b"(ebx), "=c"(ecx), "=d"(edx)
        : "a"(1U), "c"(0U));

    return (edx & (1U << 16)) != 0;
}

}

void setup_memory_types()
{
    static const u32 PAT_MSR = 0x277;
    static const u32 WC_ENTRY = 4;      /* PTE bit PAT=1, PCD=0, PWT=0 */
    static const u64 PAT_TYPE_WC = 0x01;
    static const u64 PAT_ENTRY_MASK = 0xFF;

    if (!cpu_has_pat())
    {
        klog(0, "PAT: not supported, MMIO stays uncached");
        return;
    }

    u64 pat = read_msr(PAT_MSR);
    pat &= ~(PAT_ENTRY_MASK << (WC_ENTRY * 8));
    pat |= PAT_TYPE_WC << (WC_ENTRY * 8);

    /* Changing a memory type wants the caches flushed and the TLB clean
       (SDM 11.11.8). Interrupts are still off here on both the BSP and the
       APs, and entry 4 is not used by any existing mapping. */
    asm volatile("wbinvd" ::: "memory");
    write_msr(PAT_MSR, pat);
    asm volatile("wbinvd" ::: "memory");
    tlb_flush_all();

    write_combining_ready = true;

    klog(0, "PAT: 0x%lX, entry %lu = WC", (ulong)pat, (ulong)WC_ENTRY);
}

bool is_write_combining_available()
{
    return write_combining_ready;
}

ulong cycle_counter_hz()
{
    auto& tsc = kernel::Tsc::get_instance();
    return tsc.is_calibrated() ? tsc.get_freq_hz() : 0;
}

bool setup_serializing_lfence()
{
    static const u32 LEAF_FEATURES = 1;
    static const u32 FEATURES_ECX_HYPERVISOR = 1U << 31;
    /* The first family with the MSR, and the one after it without: 11h
       (Griffin) has no DE_CFG, and serializes LFENCE as 0Fh does. */
    static const u32 FAMILY_FIRST_DE_CFG = 0x10;
    static const u32 FAMILY_GRIFFIN = 0x11;
    static const u32 AMD_DE_CFG_MSR = 0xC0011029;
    static const u64 DE_CFG_LFENCE_SERIALIZE = 1ULL << 1;

    CpuVendor vendor = cpu_vendor();
    if (vendor != CpuVendor::Amd && vendor != CpuVendor::Hygon)
        return false;

    CpuidResult f = cpuid(LEAF_FEATURES);
    if (f.ecx & FEATURES_ECX_HYPERVISOR)
        return false;
    u32 family = cpu_family(f);
    if (family < FAMILY_FIRST_DE_CFG || family == FAMILY_GRIFFIN)
        return false;

    u64 cfg = read_msr(AMD_DE_CFG_MSR);
    if (cfg & DE_CFG_LFENCE_SERIALIZE)
        return false;
    write_msr(AMD_DE_CFG_MSR, cfg | DE_CFG_LFENCE_SERIALIZE);
    return true;
}

namespace
{

/* CPUID.(EAX=7,ECX=0):EDX[30]: IA32_CORE_CAPABILITIES is there to read, and
   its bit 5 that the part raises #AC on a split lock once MSR_TEST_CTRL's
   bit 29 asks it to (SDM vol. 4, 2.1 and vol. 3A, 9.13) */
const u32 LEAF_STRUCTURED = 7;
const u32 STRUCTURED_EDX_CORE_CAPABILITIES = 1U << 30;
const u32 CORE_CAPABILITIES_MSR = 0xCF;
const u64 CORE_CAPABILITIES_SPLIT_LOCK_DETECT = 1ULL << 5;
const u32 TEST_CTRL_MSR = 0x33;
const u64 TEST_CTRL_SPLIT_LOCK_DETECT = 1ULL << 29;

/* The logical CPUs whose bring-up turned detection on: a bit
   each, set once and never cleared -- what the MSR says at any moment is
   not it, a hypervisor's step past a guest's split lock turning the core's
   off for an instruction */
const ulong SPLIT_LOCK_CPUS = kernel::MAX_CPUS;
u64 split_lock_cpus[kernel::CpuSet::WORDS];
/* The boot CPU's turned on: the APs follow it, and none where it did not */
bool split_lock_boot;

bool cpu_detects_split_locks()
{
    static const u32 LEAF_FEATURES = 1;
    static const u32 FEATURES_ECX_HYPERVISOR = 1U << 31;

    /* Not under a hypervisor, as Linux's split_lock_setup has it: one that
       lists the capability need not take the MSR's write, and a #GP from it
       here is a panic at boot. Its host detects the guest's split locks, if
       anyone does. */
    if (cpu_vendor() != CpuVendor::Intel || cpuid(0).eax < LEAF_STRUCTURED)
        return false;
    if (cpuid(LEAF_FEATURES).ecx & FEATURES_ECX_HYPERVISOR)
        return false;
    if ((cpuid(LEAF_STRUCTURED).edx & STRUCTURED_EDX_CORE_CAPABILITIES) == 0)
        return false;
    return (read_msr(CORE_CAPABILITIES_MSR) & CORE_CAPABILITIES_SPLIT_LOCK_DETECT) != 0;
}

}

bool setup_split_lock_detect(bool boot_cpu)
{
    if (kernel::Parameters::get_instance().is_split_lock_off())
        return false;
    if (!boot_cpu && !__atomic_load_n(&split_lock_boot, __ATOMIC_ACQUIRE))
        return false;

    const ulong cpu = get_current_cpu_hw_id();
    if (cpu >= SPLIT_LOCK_CPUS || !cpu_detects_split_locks())
        return false;

    /* Read back: a hypervisor below that lists the capability and drops the
       write -- or a part that has it on some of its cores -- leaves it off,
       and a CPU that says so is not one whose #AC is a split lock */
    write_msr(TEST_CTRL_MSR, read_msr(TEST_CTRL_MSR) | TEST_CTRL_SPLIT_LOCK_DETECT);
    if ((read_msr(TEST_CTRL_MSR) & TEST_CTRL_SPLIT_LOCK_DETECT) == 0)
        return false;

    __atomic_fetch_or(&split_lock_cpus[cpu / 64], 1ULL << (cpu % 64), __ATOMIC_RELEASE);
    if (boot_cpu)
        __atomic_store_n(&split_lock_boot, true, __ATOMIC_RELEASE);
    return true;
}

bool split_lock_detect_here()
{
    const ulong cpu = get_current_cpu_hw_id();
    return cpu < SPLIT_LOCK_CPUS && (__atomic_load_n(&split_lock_cpus[cpu / 64], __ATOMIC_ACQUIRE) & (1ULL << (cpu % 64))) != 0;
}

bool split_lock_detect_set(bool on)
{
    if (!split_lock_detect_here())
        return false;

    const u64 ctrl = read_msr(TEST_CTRL_MSR);
    const u64 want = on ? (ctrl | TEST_CTRL_SPLIT_LOCK_DETECT) : (ctrl & ~TEST_CTRL_SPLIT_LOCK_DETECT);
    if (want != ctrl)
        write_msr(TEST_CTRL_MSR, want);
    return true;
}

ulong split_lock_detect_cpus()
{
    ulong count = 0;
    for (auto& bits : split_lock_cpus)
        count += __builtin_popcountll(__atomic_load_n(&bits, __ATOMIC_ACQUIRE));
    return count;
}

bool split_lock()
{
    /* Two cache lines, and the four bytes of the add across the boundary
       between them. Its address in a register: no C++ access of a
       misaligned u32 is made, only the instruction's. */
    static const ulong LINE_BYTES = 64;
    static const ulong ACROSS = LINE_BYTES - 2;
    alignas(LINE_BYTES) static u8 lines[2 * LINE_BYTES];

    const ulong addr = reinterpret_cast<ulong>(&lines[ACROSS]);
    asm volatile("lock addl $0, (%0)" :: "r"(addr) : "memory", "cc");
    return true;
}

bool setup_cpu_performance(CpuPerformance* out)
{
    static const u32 LEAF_BASIC = 0;
    static const u32 LEAF_FEATURES = 1;
    static const u32 LEAF_POWER = 6;
    static const u32 FEATURES_ECX_HYPERVISOR = 1U << 31;
    /* CPUID.06H:EAX: HWP, and its energy/performance preference field. */
    static const u32 POWER_EAX_HWP = 1U << 7;
    static const u32 POWER_EAX_HWP_EPP = 1U << 10;
    static const u32 PM_ENABLE_MSR = 0x770;
    static const u64 PM_ENABLE_HWP = 1ULL << 0;
    static const u32 HWP_CAPABILITIES_MSR = 0x771;
    static const u32 HWP_REQUEST_MSR = 0x774;
    /* Every field of both MSRs used here is a byte. */
    static const u64 FIELD_MASK = 0xFF;
    static const u32 CAP_HIGHEST_SHIFT = 0;
    static const u32 CAP_GUARANTEED_SHIFT = 8;
    static const u32 CAP_LOWEST_SHIFT = 24;
    static const u32 REQ_MIN_SHIFT = 0;
    static const u32 REQ_MAX_SHIFT = 8;
    static const u32 REQ_DESIRED_SHIFT = 16;
    static const u32 REQ_EPP_SHIFT = 24;

    *out = CpuPerformance{};
    if (kernel::Parameters::get_instance().is_hwp_off())
        return false;
    if (cpuid(LEAF_BASIC).eax < LEAF_POWER)
        return false;
    if (cpuid(LEAF_FEATURES).ecx & FEATURES_ECX_HYPERVISOR)
        return false;
    u32 power = cpuid(LEAF_POWER).eax;
    if (!(power & POWER_EAX_HWP))
        return false;

    /* HWP on first: every HWP MSR but IA32_PM_ENABLE and the interrupt
       one may be touched only once it is (SDM 15.4.2). A first version read
       the capabilities before, and the EX44 -- no serial port, no network up
       yet -- never answered from that boot and had to be reset by hand. */
    u64 enable = read_msr(PM_ENABLE_MSR);
    if (!(enable & PM_ENABLE_HWP))
        write_msr(PM_ENABLE_MSR, enable | PM_ENABLE_HWP);

    /* A range that makes no sense leaves HWP choosing within whatever
       request it starts with, rather than one built from it. */
    u64 caps = read_msr(HWP_CAPABILITIES_MSR);
    u64 highest = (caps >> CAP_HIGHEST_SHIFT) & FIELD_MASK;
    u64 guaranteed = (caps >> CAP_GUARANTEED_SHIFT) & FIELD_MASK;
    u64 lowest = (caps >> CAP_LOWEST_SHIFT) & FIELD_MASK;
    if (highest == 0 || lowest > highest || guaranteed > highest)
        return false;

    /* The whole range, and no desired level: the CPU picks its clock
       itself, inside it. What else the request holds -- an activity window,
       a package-level request -- stays as firmware left it. */
    u64 request = read_msr(HWP_REQUEST_MSR);
    request &= ~((FIELD_MASK << REQ_MIN_SHIFT) | (FIELD_MASK << REQ_MAX_SHIFT) | (FIELD_MASK << REQ_DESIRED_SHIFT));
    request |= (lowest << REQ_MIN_SHIFT) | (highest << REQ_MAX_SHIFT);
    /* The preference hwp_epp= says, intel_pstate's balance_performance
       (0x80) unless told */
    if (power & POWER_EAX_HWP_EPP)
    {
        request &= ~(FIELD_MASK << REQ_EPP_SHIFT);
        request |= ((u64)kernel::Parameters::get_instance().get_hwp_epp() & FIELD_MASK) << REQ_EPP_SHIFT;
    }
    write_msr(HWP_REQUEST_MSR, request);

    out->lowest = (u32)lowest;
    out->guaranteed = (u32)guaranteed;
    out->highest = (u32)highest;
    out->epp = (power & POWER_EAX_HWP_EPP) ? (u32)((request >> REQ_EPP_SHIFT) & FIELD_MASK) : 0;
    return true;
}

/* What idle sleeps with (setup_idle): the deep MWAIT hint, and whether it
   is set up -- written on the BSP before any AP starts, and only read
   after. The line MONITOR arms is one nothing writes: an interrupt is what
   wakes an idle CPU here, as from a HLT. */
static u32 idle_mwait_hint;
static u32 idle_mwait_mid_hint;
static bool idle_mwait_mid_on;
static bool idle_mwait_on;
static u64 idle_monitor_line[8] __attribute__((aligned(64)));

bool setup_idle(u32* hint, u32* mid)
{
    static const u32 LEAF_BASIC = 0;
    static const u32 LEAF_FEATURES = 1;
    static const u32 LEAF_MWAIT = 5;
    static const u32 LEAF_POWER = 6;
    static const u32 FEATURES_ECX_MONITOR = 1U << 3;
    static const u32 FEATURES_ECX_HYPERVISOR = 1U << 31;
    static const u32 POWER_EAX_ARAT = 1U << 2;
    /* Leaf 5, ECX: MWAIT's extensions enumerated, and among them an
       interrupt ending an MWAIT though interrupts are masked */
    static const u32 MWAIT_ECX_EXTENSIONS = 1U << 0;
    static const u32 MWAIT_ECX_INTERRUPT_BREAK = 1U << 1;
    /* Leaf 5, EDX: the sub-states MWAIT takes of each C-state, four bits
       each, C0 first -- of C-state n, the hint's bits 7:4 are n - 1 and its
       bits 3:0 the sub-state */
    static const u32 MWAIT_STATES = 8;
    static const u32 MWAIT_STATE_BITS = 4;
    static const u32 MWAIT_STATE_MASK = 0xF;
    /* MWAIT's C3, whose hint is 0x20: a core's C6 on Intel's parts */
    static const u32 MWAIT_MID_STATE = 3;

    *hint = 0;
    *mid = 0;
    if (!kernel::Parameters::get_instance().is_idle_mwait())
        return false;
    if (cpuid(LEAF_BASIC).eax < LEAF_POWER)
        return false;
    CpuidResult f = cpuid(LEAF_FEATURES);
    if (!(f.ecx & FEATURES_ECX_MONITOR) || (f.ecx & FEATURES_ECX_HYPERVISOR))
        return false;
    if (!(cpuid(LEAF_POWER).eax & POWER_EAX_ARAT))
        return false;
    CpuidResult mwait = cpuid(LEAF_MWAIT);
    static const u32 MWAIT_ECX_NEEDED = MWAIT_ECX_EXTENSIONS | MWAIT_ECX_INTERRUPT_BREAK;
    if ((mwait.ecx & MWAIT_ECX_NEEDED) != MWAIT_ECX_NEEDED)
        return false;
    u32 states = mwait.edx;
    for (u32 n = MWAIT_STATES - 1; n >= 1; n--)
    {
        u32 subs = (states >> (n * MWAIT_STATE_BITS)) & MWAIT_STATE_MASK;
        if (subs != 0)
        {
            idle_mwait_hint = ((n - 1) << MWAIT_STATE_BITS) | (subs - 1);
            idle_mwait_on = true;
            *hint = idle_mwait_hint;
            /* The state between, where it is offered and is not the
               deepest: its first sub-state */
            u32 mid_subs = (states >> (MWAIT_MID_STATE * MWAIT_STATE_BITS)) & MWAIT_STATE_MASK;
            if (n > MWAIT_MID_STATE && mid_subs != 0)
            {
                idle_mwait_mid_hint = (MWAIT_MID_STATE - 1) << MWAIT_STATE_BITS;
                idle_mwait_mid_on = true;
                *mid = idle_mwait_mid_hint;
            }
            return true;
        }
    }
    return false;
}

bool idle_masked()
{
    return idle_mwait_on;
}

bool set_cpu_epp(u32 epp)
{
    static const u32 LEAF_BASIC = 0;
    static const u32 LEAF_FEATURES = 1;
    static const u32 LEAF_POWER = 6;
    static const u32 FEATURES_ECX_HYPERVISOR = 1U << 31;
    static const u32 POWER_EAX_HWP = 1U << 7;
    static const u32 POWER_EAX_HWP_EPP = 1U << 10;
    static const u32 PM_ENABLE_MSR = 0x770;
    static const u64 PM_ENABLE_HWP = 1ULL << 0;
    static const u32 HWP_REQUEST_MSR = 0x774;
    static const u64 FIELD_MASK = 0xFF;
    static const u32 REQ_EPP_SHIFT = 24;

    /* Only where setup_cpu_performance put HWP in charge: every HWP MSR but
       IA32_PM_ENABLE is out of bounds until HWP is on (SDM 15.4.2) */
    if (cpuid(LEAF_BASIC).eax < LEAF_POWER)
        return false;
    if (cpuid(LEAF_FEATURES).ecx & FEATURES_ECX_HYPERVISOR)
        return false;
    u32 power = cpuid(LEAF_POWER).eax;
    if ((power & (POWER_EAX_HWP | POWER_EAX_HWP_EPP)) != (POWER_EAX_HWP | POWER_EAX_HWP_EPP))
        return false;
    if (!(read_msr(PM_ENABLE_MSR) & PM_ENABLE_HWP))
        return false;
    u64 request = read_msr(HWP_REQUEST_MSR);
    request &= ~(FIELD_MASK << REQ_EPP_SHIFT);
    request |= ((u64)epp & FIELD_MASK) << REQ_EPP_SHIFT;
    write_msr(HWP_REQUEST_MSR, request);
    return true;
}

bool read_clock_counters(ClockCounters* out)
{
    static const u32 LEAF_BASIC = 0;
    static const u32 LEAF_FEATURES = 1;
    static const u32 LEAF_POWER = 6;
    static const u32 FEATURES_ECX_HYPERVISOR = 1U << 31;
    static const u32 POWER_ECX_APERF_MPERF = 1U << 0;
    static const u32 MPERF_MSR = 0xE7;
    static const u32 APERF_MSR = 0xE8;

    *out = ClockCounters{};
    if (cpuid(LEAF_BASIC).eax < LEAF_POWER)
        return false;
    if (cpuid(LEAF_FEATURES).ecx & FEATURES_ECX_HYPERVISOR)
        return false;
    if (!(cpuid(LEAF_POWER).ecx & POWER_ECX_APERF_MPERF))
        return false;
    /* MPERF and APERF first, the TSC last and beside them: what the window
       divides by is never narrower than what it divides */
    out->mperf = read_msr(MPERF_MSR);
    out->aperf = read_msr(APERF_MSR);
    out->tsc = read_tsc();
    return true;
}

bool setup_cpu_c1e(bool* was_on, bool* on)
{
    static const u32 LEAF_VENDOR = 0;
    static const u32 LEAF_FEATURES = 1;
    static const u32 LEAF_POWER = 6;
    static const u32 FEATURES_ECX_HYPERVISOR = 1U << 31;
    static const u32 POWER_EAX_HWP = 1U << 7;
    /* MSR_POWER_CTL, every Intel core since Nehalem's; bit 1 lets the CPU
       turn a C1 request into C1E (SDM vol. 4) */
    static const u32 POWER_CTL_MSR = 0x1FC;
    static const u64 POWER_CTL_C1E = 1ULL << 1;

    *was_on = false;
    *on = false;
    /* Only where nos idles by MWAIT -- what setup_idle decided, on the BSP
       before any AP -- and so on bare metal: a C1 it asks for is a C1 it
       means. HWP stands for "a part with the MSR": every Intel CPU with
       HWP has it, and one without is no part nos runs on. */
    if (!idle_mwait_on)
        return false;
    CpuidResult vendor = cpuid(LEAF_VENDOR);
    if (cpu_vendor(vendor) != CpuVendor::Intel || vendor.eax < LEAF_POWER)
        return false;
    if (cpuid(LEAF_FEATURES).ecx & FEATURES_ECX_HYPERVISOR)
        return false;
    if (!(cpuid(LEAF_POWER).eax & POWER_EAX_HWP))
        return false;

    u64 ctl = read_msr(POWER_CTL_MSR);
    *was_on = (ctl & POWER_CTL_C1E) != 0;
    if (*was_on && !kernel::Parameters::get_instance().is_c1e_firmware())
    {
        write_msr(POWER_CTL_MSR, ctl & ~POWER_CTL_C1E);
        ctl = read_msr(POWER_CTL_MSR);
    }
    *on = (ctl & POWER_CTL_C1E) != 0;
    return true;
}

void cpu_idle_masked(IdleDepth depth)
{
    /* ECX bit 0: an interrupt ends the MWAIT though interrupts are off --
       one already pending ends it at once -- and is taken once they are on
       again. C1 is hint 0, as a HLT. */
    static const ulong MWAIT_INTERRUPT_BREAK = 1;
    static const ulong MWAIT_C1 = 0;
    ulong hint = MWAIT_C1;
    if (depth == IdleDepth::Deep && idle_mwait_on)
        hint = idle_mwait_hint;
    else if (depth == IdleDepth::Mid && idle_mwait_mid_on)
        hint = idle_mwait_mid_hint;
    asm volatile("monitor" : : "a"(idle_monitor_line), "c"(0UL), "d"(0UL) : "memory");
    asm volatile("mwait" : : "a"(hint), "c"(MWAIT_INTERRUPT_BREAK) : "memory");
}

ulong mmio_premapped_va(ulong phys_addr, ulong size_bytes)
{
    (void)phys_addr;
    (void)size_bytes;
    return 0;
}

void sync_instruction_cache(ulong va, ulong size)
{
    /* Instruction fetch snoops stores on x86, this CPU's and every other's:
       code written through a data mapping can be fetched as soon as its
       pages are mapped executable. Nothing to clean, nothing to invalidate. */
    (void)va;
    (void)size;
}

u16 module_elf_machine()
{
    return kernel::elf::MACHINE_X86_64;
}

ModuleReloc classify_module_reloc(u32 type)
{
    /* x86-64 psABI numbering */
    static const u32 REL_NONE = 0;
    static const u32 REL64 = 1;       /* R_X86_64_64: a pointer in data */
    static const u32 REL_GLOB_DAT = 6;  /* R_X86_64_GLOB_DAT: a GOT slot */
    static const u32 REL_JUMP_SLOT = 7; /* R_X86_64_JUMP_SLOT: a PLT's slot */
    static const u32 REL_RELATIVE = 8; /* R_X86_64_RELATIVE */

    switch (type)
    {
    case REL_NONE:
        return ModuleReloc::None;
    case REL_RELATIVE:
        return ModuleReloc::Relative;
    case REL64:
    case REL_GLOB_DAT:
    case REL_JUMP_SLOT:
        return ModuleReloc::Symbol;
    default:
        return ModuleReloc::Unsupported;
    }
}

/* The ABI's stack alignment: RSP on a 16-byte boundary at every call, so
   that a function is entered 8 below one. */
static const ulong ABI_STACK_ALIGN = 16;

/* A new task's first instructions (asm.asm): the entry function in rbx,
   its argument in rdi */
extern "C" void task_entry_thunk();

ulong build_task_frame(ulong stack_top, ulong entry, ulong arg)
{
    /* What switch_context finds on a task it has never run, as it would on
       one it had switched out. It calls its callback on the new stack before
       it pops the registers: the registers' frame is on a boundary, as it is
       after switch_context's own pushes in a task that called it. Then its
       `ret` -- to task_entry_thunk, reached as a caller is come back to, on
       a boundary, which calls the entry function: entered 8 below one.

       The frame used to be made for the `ret` alone, straight into the
       entry function: right for that, and the callback before it -- every
       task's first switch_complete -- was called 8 off the boundary. With
       no SSE in this kernel nothing faulted on it; the ABI is the
       compiler's to rely on all the same.

       Worked out from the top rounded down, not from where Task::Stack
       happens to put stack_top. */
    static_assert(sizeof(kernel::Context) % ABI_STACK_ALIGN == sizeof(ulong),
        "switch_context's pushes leave a called function's stack on a boundary");

    ulong* top = (ulong *)(stack_top & ~(ABI_STACK_ALIGN - 1));
    /* Nothing above the thunk: 0 ends a backtrace there
       (StackTrace::capture_from), where the stack's poison read as one more
       frame of every task's */
    top[-1] = 0;
    top[-2] = 0;
    top[-3] = (ulong)&task_entry_thunk; /* what switch_context's ret pops */
    kernel::Context* regs = (kernel::Context*)((ulong)&top[-3] - sizeof(*regs));
    stdlib::mem_set(regs, 0, sizeof(*regs));
    regs->rbx = entry;       /* the thunk calls it (asm.asm) */
    regs->rdi = arg;         /* 1st argument for the entry function */
    regs->rflags = (1 << 9); /* IF */
    return (ulong)regs;
}

namespace
{

void print_feature(stdlib::Printer& con, const char* name, bool present,
    const char* why)
{
    con.printf("  %s %s  %s\n", present ? "yes" : "NO ", name, why);
}

}

static const u32 EXTENDED_LEAF_BASE = 0x80000000;

/* The brand string, leaves 0x80000002-4, into brand -- "" where the CPU has
   none */
static void read_brand(char (&brand)[49], u32 max_extended)
{
    brand[0] = '\0';
    if (max_extended >= EXTENDED_LEAF_BASE + 4)
    {
        for (u32 i = 0; i < 3; i++)
        {
            CpuidResult b = cpuid(EXTENDED_LEAF_BASE + 2 + i);
            stdlib::mem_cpy(&brand[i * 16 + 0], &b.eax, 4);
            stdlib::mem_cpy(&brand[i * 16 + 4], &b.ebx, 4);
            stdlib::mem_cpy(&brand[i * 16 + 8], &b.ecx, 4);
            stdlib::mem_cpy(&brand[i * 16 + 12], &b.edx, 4);
        }
        brand[48] = '\0';
    }
}

void cpu_model(char* buf, unsigned long len)
{
    if (buf == nullptr || len == 0)
        return;

    char brand[49];
    read_brand(brand, cpuid(EXTENDED_LEAF_BASE).eax);
    /* Intel pads it with blanks in front */
    const char* model = brand;
    while (*model == ' ')
        model++;
    stdlib::sn_printf(buf, len, "%s", model);
}

void print_cpu_info(stdlib::Printer& con)
{
    CpuidResult r0 = cpuid(0);

    /* Vendor string is EBX:EDX:ECX, in that order. */
    char vendor[13];
    stdlib::mem_cpy(&vendor[0], &r0.ebx, 4);
    stdlib::mem_cpy(&vendor[4], &r0.edx, 4);
    stdlib::mem_cpy(&vendor[8], &r0.ecx, 4);
    vendor[12] = '\0';

    u32 max_extended = cpuid(EXTENDED_LEAF_BASE).eax;

    char brand[49];
    read_brand(brand, max_extended);

    CpuidResult r1 = cpuid(1);

    /* Family and model carry their extended halves above 0xF / 0x6
       respectively (SDM 3-217). */
    /* The model's extension goes by the base family, before its own
       extension is added: asked of the sum, every AMD part since family
       10h -- base 0xF, and 0x17 or 0x19 once extended -- had its model
       printed without the upper half. */
    const ulong base_family = (r1.eax >> 8) & 0xF;
    ulong family = base_family;
    ulong model = (r1.eax >> 4) & 0xF;
    ulong stepping = r1.eax & 0xF;
    if (base_family == 0xF)
        family = family + ((r1.eax >> 20) & 0xFF);
    if (base_family == 0x6 || base_family == 0xF)
        model = model + (((r1.eax >> 16) & 0xF) << 4);

    con.printf("vendor %s\n", vendor);
    if (brand[0] != '\0')
        con.printf("model  %s\n", brand);
    con.printf("family %lu model %lu stepping %lu, max leaf 0x%lX ext 0x%lX\n",
        family, model, stepping, (ulong)r0.eax, (ulong)max_extended);

    CpuidResult ext1 = (max_extended >= EXTENDED_LEAF_BASE + 1)
        ? cpuid(EXTENDED_LEAF_BASE + 1) : CpuidResult{0, 0, 0, 0};
    CpuidResult ext7 = (max_extended >= EXTENDED_LEAF_BASE + 7)
        ? cpuid(EXTENDED_LEAF_BASE + 7) : CpuidResult{0, 0, 0, 0};
    CpuidResult r6 = (r0.eax >= 6) ? cpuid(6) : CpuidResult{0, 0, 0, 0};

    con.printf("features the kernel depends on:\n");
    print_feature(con, "pdpe1gb ", (ext1.edx & (1u << 26)) != 0,
        "1GiB pages: RAM above 4GiB");
    print_feature(con, "nx      ", (ext1.edx & (1u << 20)) != 0,
        "no-execute: W^X");
    print_feature(con, "pat     ", (r1.edx & (1u << 16)) != 0,
        "write-combining framebuffer");
    print_feature(con, "invtsc  ", (ext7.edx & (1u << 8)) != 0,
        "invariant tsc: timekeeping");
    print_feature(con, "arat    ", (r6.eax & (1u << 2)) != 0,
        "always-running apic timer: the per-cpu tick");
    print_feature(con, "x2apic  ", (r1.ecx & (1u << 21)) != 0,
        "firmware may hand off in this mode");
    print_feature(con, "tscdl   ", (r1.ecx & (1u << 24)) != 0,
        "tsc-deadline timer (unused)");
    print_feature(con, "cx16    ", (r1.ecx & (1u << 13)) != 0,
        "cmpxchg16b (unused)");
    print_feature(con, "hyperv  ", (r1.ecx & (1u << 31)) != 0,
        "running under a hypervisor");

    /* What the profiler can sample with. The two vendors enumerate entirely
       different things here, and CPUID.0AH on an AMD part reads back as
       zeroes -- printing it there would say "no counters" about a machine
       that has six. */
    if (cpu_vendor(r0) == CpuVendor::Amd)
    {
        /* Fn8000_0022 is PerfMonV2: global control and status, Zen 4 and
           later, and the only place AMD states a counter count. Without it
           the count follows Fn8000_0001_ECX[PerfCtrExtCore]: six with, the
           four legacy ones without. Width is 48 bits on every AMD part and
           is enumerated nowhere. */
        CpuidResult r22 = (max_extended >= EXTENDED_LEAF_BASE + 0x22)
            ? cpuid(EXTENDED_LEAF_BASE + 0x22) : CpuidResult{0, 0, 0, 0};
        bool perf_mon_v2 = (r22.eax & 1u) != 0;
        bool ext_core = (ext1.ecx & (1u << 23)) != 0;

        con.printf("amd perfmon: %lu core counters 48 bits, perfctr-core %s, "
            "perfmon v2 %s\n",
            perf_mon_v2 ? (ulong)(r22.ebx & 0xF) : (ext_core ? 6UL : 4UL),
            ext_core ? "yes" : "NO", perf_mon_v2 ? "yes" : "no");
    }
    else
    {
        /* CPUID.0AH: architectural performance monitoring. Version 0 means
           the counters are not there to program -- which is the case under
           TCG, and is what decides whether this machine can sample faster
           than its tick. */
        CpuidResult r10 = (r0.eax >= 0xA) ? cpuid(0xA) : CpuidResult{0, 0, 0, 0};
        ulong perf_version = r10.eax & 0xFF;
        con.printf("arch perfmon: version %lu, %u general counters %u bits, "
            "%lu fixed counters %lu bits\n",
            perf_version, (r10.eax >> 8) & 0xFF, (r10.eax >> 16) & 0xFF,
            (ulong)(r10.edx & 0x1F), (ulong)((r10.edx >> 5) & 0xFF));
    }

    con.printf("profile sampling: %s\n",
        pmu_available() ? pmu_name() : "tick only");

    /* Only ever non-zero on AMD, and only after a profiling run. Printed
       here because the NMI that produced it could not safely say so
       itself. */
    ulong spurious = kernel::Pmu::spurious_nmi_count();
    if (spurious != 0)
        con.printf("  %lu late performance-counter nmis absorbed\n", spurious);
}

bool pmu_available()
{
    return kernel::Pmu::available();
}

bool pmu_start()
{
    return kernel::Pmu::start(kernel::Pmu::DEFAULT_PERIOD);
}

void pmu_stop()
{
    kernel::Pmu::stop();
}

const char* pmu_name()
{
    return kernel::Pmu::name();
}

void print_cpu_state(stdlib::Printer& con)
{
    con.printf("ss 0x%lX cs 0x%lX ds 0x%lX gs 0x%lX fs 0x%lX es 0x%lX",
        (ulong)get_ss(), (ulong)get_cs(), (ulong)get_ds(),
        (ulong)get_gs(), (ulong)get_fs(), (ulong)get_es());

    con.printf("rflags 0x%lX rsp 0x%lX rip 0x%lX\n",
        get_rflags(), get_rsp(), get_rip());

    con.printf("cr0 0x%lX cr2 0x%lX cr3 0x%lX cr4 0x%lX",
        get_cr0(), get_cr2(), get_cr3(), get_cr4());
}

ulong task_saved_frame_pointer(ulong saved_sp, ulong stack_base, ulong stack_limit)
{
    /* switch_context's PushAll is a Context, all of it */
    if (saved_sp % sizeof(ulong) != 0 || saved_sp < stack_base || saved_sp > stack_limit ||
        stack_limit - saved_sp < sizeof(kernel::Context))
        return 0;

    return ((kernel::Context*)saved_sp)->rbp;
}

void run_on_stack(ulong stack_top, void (*fn)(void*), void* ctx)
{
    /* Rounded down before the call, as arm64_run_on_stack does. Task::Stack's
       stack_top sits 8 below a boundary, and a call from there entered every
       function on the boot and idle stacks 8 off the ABI -- which nothing
       noticed, the kernel using no SSE, until a UBSan build (docs/build.md)
       found a 16-aligned local 8 off. */
    ulong top = stack_top & ~(ABI_STACK_ALIGN - 1);
    asm volatile(
        "movq %1, %%rsp\n\t"
        "callq *%0\n\t"
        :: "a"(fn), "r"(top), "D"(ctx)
        : "memory");
    klog(0, "run_on_stack: fn returned");
    while (1)
        cpu_halt();
}

namespace
{

bool use_vga()
{
    return !kernel::Parameters::get_instance().is_console_serial();
}

bool use_serial()
{
    return !kernel::Parameters::get_instance().is_console_vga();
}

}

void console_out(const char *s)
{
    if (use_vga())
        kernel::screen::print_string(s);
    if (use_serial())
        kernel::Serial::get_instance().print_string(s);
}

void console_out_backspace()
{
    if (use_vga())
        kernel::screen::backspace();
    if (use_serial())
        kernel::Serial::get_instance().backspace();
}

void console_out_clear()
{
    if (use_vga())
        kernel::screen::cls();
    if (use_serial())
    {
        /* ANSI escape: clear screen and move cursor home */
        kernel::Serial::get_instance().print_string("\033[2J\033[H");
    }
}

void console_write(const char *msg)
{
    /* Into the serial ring; out of it by the UART's interrupt once that is
       set up, and before that at once */
    kernel::Serial::get_instance().print_string(msg);

    /* The boot trace goes out the serial port and is mirrored on the screen
       only on request -- redrawing glyphs for every line costs a full
       repaint per scrolled row. A machine with no UART has nowhere else to
       put it, so there the mirror is the default rather than the option. */
    if ((kernel::Parameters::get_instance().is_trace_vga() ||
         !kernel::Serial::get_instance().is_present()) &&
        kernel::screen::is_ready())
    {
        kernel::screen::print_string(msg);
    }
}

void console_panic_write(const char *msg)
{
    kernel::Serial::get_instance().panic_print_string(msg);
    if (kernel::screen::is_ready())
        kernel::screen::panic_print_string(msg);
}

void power_off()
{
    /* A PM1 control register (ACPI 4.8.3.2.1): the sleep type in bits 10
       to 12, and SLP_EN, the write of which enters it */
    static const unsigned SLP_TYP_SHIFT = 10;
    static const u16 SLP_TYP_MASK = 7U << SLP_TYP_SHIFT;
    static const u16 SLP_EN = 1U << 13;
    /* The last port a register of a word can be at */
    static const ulong PORT_MAX = 0xFFFE;
    static const int SETTLE_SPINS = 1000000;
    static const u32 LEAF_FEATURES = 1;
    static const u32 FEATURES_ECX_HYPERVISOR = 1U << 31;
    /* Where QEMU's machines have PM1a_CNT, S5 there being sleep type 0; and
       its isa-debug-exit device */
    static const u16 QEMU_PM1A_CNT = 0x604;
    static const u16 QEMU_DEBUG_EXIT = 0xF4;

    /* What the serial ring holds out now, and every line after this at
       once: the next instant may be the machine's last */
    kernel::Serial::get_instance().stop_tx_interrupt();

    auto& acpi = kernel::Acpi::get_instance();
    const ulong pm1a = acpi.get_pm1a_cnt_port();
    const ulong pm1b = acpi.get_pm1b_cnt_port();
    u8 typ_a = 0;
    u8 typ_b = 0;

    /* S5 by the firmware's own account of it: the sleep types its \_S5
       names, into the PM1 control registers the FADT names. The 5 written
       here before, whatever the machine, is S5 on AMD's chipsets and S3 on
       Intel's -- where poweroff was a suspend to RAM. With no \_S5 read
       there is no type to ask for, and none is made up. */
    if (!acpi.get_s5(typ_a, typ_b))
    {
        klog(0, "poweroff: no \\_S5 of the firmware's was read, no sleep type to ask for");
    }
    else if (pm1a == 0 || pm1a > PORT_MAX || pm1b > PORT_MAX)
    {
        klog(0, "poweroff: PM1 control at 0x%lX and 0x%lX, not ports to write", pm1a, pm1b);
    }
    else
    {
        klog(0, "ACPI shutdown: SLP_TYP %lu at port 0x%lX", (ulong)typ_a, pm1a);

        /* As ACPICA does it: what the registers hold kept -- SCI_EN among
           it -- but for the two fields; the type written first by itself,
           then with SLP_EN; PM1a before PM1b */
        u16 control = inw((u16)pm1a);
        if (pm1b != 0)
            control = (u16)(control | inw((u16)pm1b));
        control = (u16)(control & ~(SLP_TYP_MASK | SLP_EN));

        const u16 control_a = (u16)(control | ((u16)typ_a << SLP_TYP_SHIFT));
        const u16 control_b = (u16)(control | ((u16)typ_b << SLP_TYP_SHIFT));
        outw((u16)pm1a, control_a);
        if (pm1b != 0)
            outw((u16)pm1b, control_b);
        outw((u16)pm1a, (u16)(control_a | SLP_EN));
        if (pm1b != 0)
            outw((u16)pm1b, (u16)(control_b | SLP_EN));

        /* Brief busy-wait for the hardware to respond */
        for (volatile int i = 0; i < SETTLE_SPINS; i = i + 1) {}
    }

    /* Still on. Under a hypervisor, QEMU's conventions are tried: they are
       ports of QEMU's, and on a real machine nobody knows whose */
    if (cpuid(LEAF_FEATURES).ecx & FEATURES_ECX_HYPERVISOR)
    {
        outw(QEMU_PM1A_CNT, SLP_EN);
        outb(QEMU_DEBUG_EXIT, 0x0);
    }

    klog(0, "poweroff: the machine is still on, halted");
    while (1) cpu_halt();
}

void reset()
{
    klog(0, "Reboot");
    kernel::Serial::get_instance().stop_tx_interrupt();
    reset_now();
}

void reset_now()
{
    static const int SETTLE_SPINS = 1000000;

    /* Try ACPI FADT RESET_REG first: parsed or not, it is only read here */
    auto& acpi = kernel::Acpi::get_instance();
    if (acpi.has_reset_reg())
    {
        outb((u16)acpi.get_reset_reg_port(), acpi.get_reset_value());
        for (volatile int i = 0; i < SETTLE_SPINS; i = i + 1) {}
    }

    /* Keyboard controller reset (pulse CPU reset line) */
    outb(0x64, 0xFE);

    /* Fallback: PCI reset register */
    outb(0xCF9, 0x06);
    for (volatile int i = 0; i < SETTLE_SPINS; i = i + 1) {}

    /* Last: a triple fault -- an IDT with no entries, and an exception it
       cannot deliver -- which every x86 machine answers with a reset. */
    struct __attribute__((packed))
    {
        u16 limit;
        u64 base;
    } no_idt = { 0, 0 };
    asm volatile("lidt %0; int3" : : "m"(no_idt) : "memory");

    while (1) cpu_halt();
}

}
