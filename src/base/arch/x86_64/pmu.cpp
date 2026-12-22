#include "pmu.h"
#include "asm.h"
#include "cpuid.h"
#include "lapic.h"

#include <hal/barrier.h>
#include <hal/cpu.h>
#include <kernel/cpu.h>

namespace kernel
{

namespace
{

/* How long the probe below may spend before giving up on a counter, in core
   cycles -- about ten microseconds on a 3 GHz part.

   Bounded by the cycle counter rather than by a count of PAUSEs on purpose:
   PAUSE is ten cycles on one part and a hundred and forty on the next, so a
   fixed number of them is a duration nobody can state -- and this is time
   spent with interrupts off. Ten microseconds is one interrupt handler, paid
   once per boot.

   It is also far more than the answer needs. A counter that is running
   advances every unhalted cycle, and one RDMSR alone is a hundred cycles on
   bare metal and a VM exit under a hypervisor, so a live counter has already
   moved by the first check and the loop returns there. Only a counter that
   is not really there spends the whole budget. */
const ulong SELF_TEST_CYCLES = 30000;

/* Does this MSR count? Interrupts are already off, so both reads come off
   one CPU's counter rather than two. */
bool msr_moves(u32 msr, u64 mask)
{
    u64 before = read_msr(msr) & mask;
    u64 deadline = hal::read_cycle_counter() + SELF_TEST_CYCLES;

    do
    {
        if ((read_msr(msr) & mask) != before)
            return true;

        cpu_relax();
    }
    while (hal::read_cycle_counter() < deadline);

    return false;
}

/* Which performance-counter interface this part speaks. Decided once, by
   CPUID, on the CPU that starts the profiler. */
enum Flavor
{
    FlavorNone = 0,
    FlavorIntel,
    FlavorAmd,
};

/* Read by every CPU that arms a counter, written once by the CPU that
   probes. Volatile so the two stores below cannot be reordered against each
   other, which is what makes Probed a safe flag to publish Kind behind. */
volatile Flavor kind = FlavorNone;
volatile bool probed;

/* Intel: architectural perfmon, fixed counter 1. SDM vol 3B, chapter 20. */
namespace intel
{

const u32 FIXED_CTR1_MSR        = 0x30A;   /* unhalted core cycles */
const u32 FIXED_CTR_CTRL_MSR     = 0x38D;
const u32 GLOBAL_STATUS_MSR     = 0x38E;
const u32 GLOBAL_CTRL_MSR       = 0x38F;
const u32 GLOBAL_OVF_CTRL_MSR    = 0x390;
const u32 DEBUG_CTL_MSR         = 0x1D9;

/* IA32_DEBUGCTL.FREEZE_PERFMON_ON_PMI. Set, the counters stop dead on the
   first overflow and stay stopped; firmware and hypervisors do set it. This
   kernel rearms explicitly, so it wants the bit clear. */
const u64 FREEZE_PERFMON_ON_PMI  = 1ULL << 12;

/* Fixed counter 1 occupies bits 4..7 of the control MSR: OS, USR, AnyThread,
   PMI. Kernel-only counting with an interrupt on overflow. */
const u64 FIXED_CTR1_ENABLE     = (1ULL << 4) | (1ULL << 7);
const u64 FIXED_CTR1_CTRL_MASK   = 0xFULL << 4;

/* Fixed counter i is bit 32+i in the global control and status MSRs. */
const u64 FIXED_CTR1_GLOBAL_BIT  = 1ULL << 33;

u8 counter_width;

u64 counter_mask()
{
    if (counter_width >= 64)
        return ~0ULL;

    return (1ULL << counter_width) - 1;
}

bool detect()
{
    CpuidResult r = cpuid(0xA);

    ulong version = r.eax & 0xFF;
    ulong fixed_count = r.edx & 0x1F;
    ulong fixed_width = (r.edx >> 5) & 0xFF;

    /* Version 2 is where the fixed counters and the global control MSRs
       arrive; counter 1 has to exist, and its width has to be sane. */
    if (version < 2 || fixed_count < 2 || fixed_width == 0 || fixed_width > 64)
        return false;

    counter_width = (u8)fixed_width;
    return true;
}

bool start(ulong period)
{
    u64 mask = counter_mask();
    if ((u64)period >= mask)
        return false;

    write_msr(DEBUG_CTL_MSR, read_msr(DEBUG_CTL_MSR) & ~FREEZE_PERFMON_ON_PMI);

    /* Off while it is being set up. */
    write_msr(GLOBAL_CTRL_MSR, read_msr(GLOBAL_CTRL_MSR) & ~FIXED_CTR1_GLOBAL_BIT);
    write_msr(GLOBAL_OVF_CTRL_MSR, FIXED_CTR1_GLOBAL_BIT);

    u64 ctrl = read_msr(FIXED_CTR_CTRL_MSR) & ~FIXED_CTR1_CTRL_MASK;
    write_msr(FIXED_CTR_CTRL_MSR, ctrl | FIXED_CTR1_ENABLE);

    /* Count up to the wrap, so the overflow lands `period` cycles from now. */
    write_msr(FIXED_CTR1_MSR, (mask - period) & mask);

    /* Deliver the overflow as an NMI: an ordinary vector would be blocked by
       exactly the interrupts-off code this is meant to be able to sample. */
    Lapic::write_lvt_perf_counter_nmi();

    write_msr(GLOBAL_CTRL_MSR, read_msr(GLOBAL_CTRL_MSR) | FIXED_CTR1_GLOBAL_BIT);
    return true;
}

void stop()
{
    write_msr(GLOBAL_CTRL_MSR, read_msr(GLOBAL_CTRL_MSR) & ~FIXED_CTR1_GLOBAL_BIT);
    write_msr(FIXED_CTR_CTRL_MSR, read_msr(FIXED_CTR_CTRL_MSR) & ~FIXED_CTR1_CTRL_MASK);
    write_msr(GLOBAL_OVF_CTRL_MSR, FIXED_CTR1_GLOBAL_BIT);

    Lapic::mask_lvt_perf_counter();
}

bool counts_for_real()
{
    /* Enabled without the PMI bit: a probe this short cannot overflow the
       counter, and an interrupt out of one would arrive with no profiler
       behind it. */
    write_msr(GLOBAL_CTRL_MSR, read_msr(GLOBAL_CTRL_MSR) & ~FIXED_CTR1_GLOBAL_BIT);
    write_msr(FIXED_CTR_CTRL_MSR,
        (read_msr(FIXED_CTR_CTRL_MSR) & ~FIXED_CTR1_CTRL_MASK) | (1ULL << 4));
    write_msr(FIXED_CTR1_MSR, 0);
    write_msr(GLOBAL_CTRL_MSR, read_msr(GLOBAL_CTRL_MSR) | FIXED_CTR1_GLOBAL_BIT);

    bool counts = msr_moves(FIXED_CTR1_MSR, counter_mask());

    stop();
    return counts;
}

bool ack_overflow(u64 saved_period)
{
    if (!(read_msr(GLOBAL_STATUS_MSR) & FIXED_CTR1_GLOBAL_BIT))
        return false;

    u64 mask = counter_mask();

    /* Rearm before clearing: the counter is already counting again, and the
       order costs nothing. */
    write_msr(FIXED_CTR1_MSR, (mask - saved_period) & mask);
    write_msr(GLOBAL_OVF_CTRL_MSR, FIXED_CTR1_GLOBAL_BIT);

    /* Delivering through the local APIC's performance-counter entry sets its
       mask bit; without clearing it there is exactly one sample per run. */
    Lapic::write_lvt_perf_counter_nmi();

    /* Belt and braces against a machine that froze the counter on the PMI
       anyway: reasserting the enable costs one write and is the difference
       between a profile and a single sample. */
    write_msr(GLOBAL_CTRL_MSR, read_msr(GLOBAL_CTRL_MSR) | FIXED_CTR1_GLOBAL_BIT);
    return true;
}

}

/* AMD: general counter 0, event PMCx076. PPR for family 17h/19h, section
   "Performance Monitor Counters". */
namespace amd
{

/* Core::X86::Msr::PERF_CTL/PERF_CTR -- the six-counter core extension,
   family 15h and later, interleaved control and counter two MSRs apart.

   AMD also has four legacy counters at 0xC0010000, going back to the K7 and
   present on every part here as aliases of the first four of these. They are
   deliberately not used: no CPUID bit says they exist, so there is nothing
   to check before writing them, and a guest whose host has turned the
   virtual PMU off takes a #GP -- which in this kernel is a panic -- from the
   first write. PerfCtrExtCore is a bit that a hypervisor with no PMU to give
   clears, and KVM does. Every MSR touched below is behind either it or
   PerfMonV2. */
const u32 CTL0_MSR = 0xC0010200;
const u32 CTR0_MSR = 0xC0010201;

/* PerfMonV2 (Zen 4 and later): global control and status, Intel-shaped.
   Counter 0 is bit 0 in all three. */
const u32 GLOBAL_STATUS_MSR    = 0xC0010300;
const u32 GLOBAL_CTL_MSR       = 0xC0010301;
const u32 GLOBAL_STATUS_CLR_MSR = 0xC0010302;
const u64 GLOBAL_CTR0_BIT      = 1ULL << 0;

/* PMCx076, "CPU Clocks not Halted": the same thing Intel's fixed counter 1
   counts, and the one AMD event number that has not moved between families
   since the K8. */
const u64 EVENT_CYCLES_NOT_HALTED = 0x76;

/* PERF_CTL: EventSelect[7:0] at 0, UnitMask at 8, USR 16, OS 17, INT 20
   (raise the local APIC's performance-counter interrupt on overflow), EN 22,
   EventSelect[11:8] at 32. Kernel-only, interrupt on overflow -- USR is left
   clear for the same reason Intel's is. */
const u64 CTL_OS   = 1ULL << 17;
const u64 CTL_INT  = 1ULL << 20;
const u64 CTL_EN   = 1ULL << 22;

/* Every AMD performance counter is 48 bits wide, and no CPUID field says so
   -- unlike Intel, where the width is enumerated. */
const ulong COUNTER_WIDTH = 48;
const u64 COUNTER_MASK = (1ULL << COUNTER_WIDTH) - 1;
const u64 COUNTER_SIGN_BIT = 1ULL << (COUNTER_WIDTH - 1);

const u32 PERF_CTR_EXT_CORE_BIT = 1u << 23;   /* CPUID Fn8000_0001_ECX */
const u32 PERF_MON_V2_BIT      = 1u << 0;    /* CPUID Fn8000_0022_EAX */

bool v2;

bool detect()
{
    u32 max_extended = cpuid(0x80000000).eax;
    if (max_extended < 0x80000001)
        return false;

    /* The one gate on the counter MSRs. It also happens to exclude QEMU's
       default `qemu64`, which calls itself an AuthenticAMD family 0Fh part
       with no performance counters behind the claim. */
    if (!(cpuid(0x80000001).ecx & PERF_CTR_EXT_CORE_BIT))
        return false;

    v2 = false;
    if (max_extended >= 0x80000022)
    {
        CpuidResult r22 = cpuid(0x80000022);

        /* Fn8000_0022_EBX[3:0] is the number of core counters. A part that
           claims PerfMonV2 and no counters is one to walk away from rather
           than to write a global enable bit for. */
        if ((r22.eax & PERF_MON_V2_BIT) != 0)
        {
            if ((r22.ebx & 0xF) == 0)
                return false;

            v2 = true;
        }
    }

    return true;
}

bool start(ulong period)
{
    /* The counter is armed below zero, so the period has to fit in the
       counter with its sign bit to spare. */
    if ((u64)period >= COUNTER_SIGN_BIT)
        return false;

    /* Off while it is being set up. Writing the whole control register
       clears the enable along with any event a previous owner left there. */
    write_msr(CTL0_MSR, 0);

    if (v2)
    {
        write_msr(GLOBAL_CTL_MSR, read_msr(GLOBAL_CTL_MSR) & ~GLOBAL_CTR0_BIT);
        write_msr(GLOBAL_STATUS_CLR_MSR, GLOBAL_CTR0_BIT);
    }

    /* Count up to the wrap from `period` cycles below it. On a part without
       the global status register this negative start is also how the
       overflow is recognised later: the sign bit is set now and clear once
       the counter has passed zero. */
    write_msr(CTR0_MSR, (0 - (u64)period) & COUNTER_MASK);

    /* Deliver the overflow as an NMI, for the same reason Intel does: an
       ordinary vector would be blocked by exactly the interrupts-off code
       this is meant to be able to sample. The local APIC entry is the same
       one on both vendors -- only the counter differs. */
    Lapic::write_lvt_perf_counter_nmi();

    write_msr(CTL0_MSR, EVENT_CYCLES_NOT_HALTED | CTL_OS | CTL_INT | CTL_EN);

    /* On a PerfMonV2 part the per-counter enable is not enough on its own:
       the global bit gates it, and it resets to zero. Writing this MSR on a
       part without PerfMonV2 would be a #GP, hence the flag. */
    if (v2)
        write_msr(GLOBAL_CTL_MSR, read_msr(GLOBAL_CTL_MSR) | GLOBAL_CTR0_BIT);

    return true;
}

void stop()
{
    if (v2)
    {
        write_msr(GLOBAL_CTL_MSR, read_msr(GLOBAL_CTL_MSR) & ~GLOBAL_CTR0_BIT);
        write_msr(GLOBAL_STATUS_CLR_MSR, GLOBAL_CTR0_BIT);
    }

    write_msr(CTL0_MSR, 0);

    Lapic::mask_lvt_perf_counter();
}

bool counts_for_real()
{
    /* Counting from zero with the interrupt bit clear: nothing here can
       overflow, and nothing here can raise an NMI with no profiler behind
       it. */
    write_msr(CTL0_MSR, 0);
    if (v2)
    {
        write_msr(GLOBAL_CTL_MSR, read_msr(GLOBAL_CTL_MSR) & ~GLOBAL_CTR0_BIT);
        write_msr(GLOBAL_STATUS_CLR_MSR, GLOBAL_CTR0_BIT);
    }

    write_msr(CTR0_MSR, 0);
    write_msr(CTL0_MSR, EVENT_CYCLES_NOT_HALTED | CTL_OS | CTL_EN);

    if (v2)
        write_msr(GLOBAL_CTL_MSR, read_msr(GLOBAL_CTL_MSR) | GLOBAL_CTR0_BIT);

    bool counts = msr_moves(CTR0_MSR, COUNTER_MASK);

    stop();
    return counts;
}

bool ack_overflow(u64 saved_period)
{
    if (v2)
    {
        if (!(read_msr(GLOBAL_STATUS_MSR) & GLOBAL_CTR0_BIT))
            return false;
    }
    else
    {
        /* No global status register to ask. The counter itself answers: it
           was armed below zero, so its sign bit is set while it is still
           counting up to the overflow and clear once it has gone past. The
           counter keeps running through the overflow on AMD, so a handful
           of cycles have already accumulated past the wrap -- they are lost
           in the rearm, and against a three-million-cycle period they do
           not move the sampling rate. */
        if (read_msr(CTR0_MSR) & COUNTER_SIGN_BIT)
            return false;
    }

    write_msr(CTR0_MSR, (0 - saved_period) & COUNTER_MASK);

    if (v2)
        write_msr(GLOBAL_STATUS_CLR_MSR, GLOBAL_CTR0_BIT);

    /* Harmless on a part that does not mask its performance-counter entry on
       delivery, and the difference between a profile and one sample on a
       part that does. */
    Lapic::write_lvt_perf_counter_nmi();
    return true;
}

}

/* Only the local tick and its NMI access this state. A nonzero reload
   means armed. Keep it per CPU, including the period, so starting a profile
   on another CPU can never race a reload. */
struct CounterState
{
    volatile u64 reload;
    volatile u64 stopped_at;
    volatile bool credit;
};

CounterState counters[MAX_CPUS];
ulong spurious_nmis[MAX_CPUS];

/* Before PerfMonV2, PMC0 keeps its final sign after it stops. A wrap with
   the interrupt still in flight is evidence even on an idle CPU which
   took no samples. Limit that evidence to one delivery within roughly
   one sampling period. A stopped counter can keep the same sign forever. */
constexpr bool draining(u64 stopped_at, u64 now)
{
    return stopped_at != 0 && now - stopped_at < Pmu::DEFAULT_PERIOD;
}

constexpr bool pending_wrap(bool v2, u64 counter)
{
    return !v2 && (counter & amd::COUNTER_SIGN_BIT) == 0;
}

static_assert(pending_wrap(false, 0));
static_assert(pending_wrap(false, 17));
static_assert(!pending_wrap(false, amd::COUNTER_MASK));
static_assert(!pending_wrap(true, 0));
static_assert(!draining(0, 1));
static_assert(draining(1, 2));
static_assert(!draining(1, 1 + Pmu::DEFAULT_PERIOD));

}

bool Pmu::available()
{
    if (probed)
    {
        /* Pairs with the publish below: Kind and everything detect() left
           behind it must be visible to a CPU that has seen Probed. */
        hal::smp_rmb();
        return kind != FlavorNone;
    }

    /* Interrupts off for the whole probe, which is bounded at SELF_TEST_CYCLES
       -- about ten microseconds, once per boot.

       Something has to pin this to one CPU: it runs in task context, and
       select_next_task_queue() will move even a running task to a lighter
       queue, so without pinning the two reads bracketing the spin can come
       off two different CPUs' counters. Task::set_cpu_affinity() would pin it
       too, but it would not stop a tick on this CPU from arming the counter
       underneath the probe -- and for ten microseconds the cheap answer is
       also the complete one. */
    ulong flags = hal::irq_save();

    Flavor found = FlavorNone;

    CpuidResult r0 = cpuid(0);

    CpuVendor vendor = cpu_vendor(r0);
    if (vendor == CpuVendor::Intel)
    {
        if (r0.eax >= 0xA && intel::detect())
            found = FlavorIntel;
    }
    else if (vendor == CpuVendor::Amd)
    {
        if (amd::detect())
            found = FlavorAmd;
    }

    /* CPUID has said the counter is there. Now make it count: under a
       hypervisor that does not virtualise the PMU the writes are accepted
       and the counter never moves, and a profiler that trusted CPUID would
       arm it on every CPU and report an empty profile with no hint as to
       why. Bounded at SELF_TEST_CYCLES, once. */
    if (found == FlavorIntel && !intel::counts_for_real())
        found = FlavorNone;
    else if (found == FlavorAmd && !amd::counts_for_real())
        found = FlavorNone;

    /* Published after the answer is complete, and after a barrier: the CPU
       running the shell gets here first, and the CPUs that go on to arm their
       own counters read Kind, counter_width and V2 on the strength of having
       seen Probed. */
    kind = found;
    hal::smp_wmb();
    probed = true;

    hal::irq_restore(flags);
    return found != FlavorNone;
}

bool Pmu::start(ulong period)
{
    /* available(), not Probed, is what decides whether there is a counter --
       but this runs from the tick, in an interrupt, and available() spins for
       tens of microseconds the first time it is asked. The profiler calls it
       from the shell before it sets a single CPU sampling, so by the time any
       tick gets here the answer is already in. If it is not, this tick stays
       on the tick. */
    if (!probed)
        return false;

    hal::smp_rmb();
    if (kind == FlavorNone)
        return false;

    /* A CPU with no slot in the armed table would take overflows that
       ack_overflow() then refuses to claim, and every one of them would reach
       the panic. Leave that CPU on the tick instead. */
    ulong index = hal::get_current_cpu_hw_id();
    if (index >= MAX_CPUS)
        return false;

    if (period < MIN_PERIOD)
        period = MIN_PERIOD;

    CounterState& cpu = counters[index];

    /* Armed before the counter is, not after: an overflow landing between the
       two is this profiler's, and the flag is what says so. */
    cpu.reload = period;
    cpu.stopped_at = 0;
    cpu.credit = false;

    if (!((kind == FlavorIntel) ? intel::start(period) : amd::start(period)))
    {
        cpu.reload = 0;
        return false;
    }

    return true;
}

void Pmu::stop()
{
    if (kind == FlavorIntel)
        intel::stop();
    else if (kind == FlavorAmd)
        amd::stop();

    ulong index = hal::get_current_cpu_hw_id();
    if (index >= MAX_CPUS)
        return;

    CounterState& cpu = counters[index];
    if (kind == FlavorAmd && cpu.reload != 0)
        cpu.stopped_at = hal::read_cycle_counter();
    cpu.reload = 0;

    /* An NMI up to the store above could still have rearmed the LVT
       after stop masked it. No further handler will unmask it now. */
    Lapic::mask_lvt_perf_counter();
}

bool Pmu::ack_overflow()
{
    if (kind == FlavorNone)
        return false;

    ulong index = hal::get_current_cpu_hw_id();
    if (index >= MAX_CPUS)
        return false;

    CounterState& cpu = counters[index];
    u64 period = cpu.reload;
    if (period == 0)
        return false;

    if (!((kind == FlavorIntel) ? intel::ack_overflow(period) : amd::ack_overflow(period)))
        return false;

    cpu.credit = true;
    return true;
}

bool Pmu::absorb_spurious_nmi()
{
    if (kind != FlavorAmd)
        return false;

    ulong index = hal::get_current_cpu_hw_id();
    if (index >= MAX_CPUS)
        return false;

    CounterState& cpu = counters[index];
    if (cpu.reload == 0)
    {
        if (!draining(cpu.stopped_at, hal::read_cycle_counter()))
            return false;
        if (!cpu.credit && !pending_wrap(amd::v2, read_msr(amd::CTR0_MSR)))
            return false;
        cpu.stopped_at = 0;
    }
    else if (!cpu.credit)
        return false;

    cpu.credit = false;
    __atomic_fetch_add(&spurious_nmis[index], 1UL, __ATOMIC_RELAXED);
    return true;
}

ulong Pmu::spurious_nmi_count()
{
    ulong total = 0;
    for (ulong i = 0; i < MAX_CPUS; i++)
        total += __atomic_load_n(&spurious_nmis[i], __ATOMIC_RELAXED);

    return total;
}

const char* Pmu::name()
{
    switch (kind)
    {
    case FlavorIntel:
        return "pmu/nmi intel fixed-ctr1";
    case FlavorAmd:
        return amd::v2 ? "pmu/nmi amd pmc0 v2" : "pmu/nmi amd pmc0";
    default:
        return "pmu/nmi";
    }
}

}
