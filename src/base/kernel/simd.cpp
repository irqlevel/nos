#include "simd.h"
#include "atomic.h"
#include "cpu.h"
#include "klog.h"
#include "preempt.h"
#include "panic.h"
#include <hal/simd.h>
#include <hal/barrier.h>
#include <hal/cpu.h>
#include <mm/new.h>
#include "tracepoint.h"

namespace kernel
{
namespace simd
{

struct Context
{
    CpuSet eligible;
    hal::SimdProfile profile;
    u32 bytes;
    u8* storage;

    void* area() const
    {
        return reinterpret_cast<void*>(stdlib::round_up(reinterpret_cast<ulong>(storage), 64UL));
    }
};

namespace
{

/* What a section may use on every CPU that has come up -- each CPU's answer
   folded in as it comes up (setup_cpu) -- FEATURES_UNSET before the first. */
const long FEATURES_UNSET = -1;
Atomic common_features(FEATURES_UNSET);

/* A CPU's section: whether one is open, the task whose preemption it took
   and what it was opened to use. This CPU's alone: written and read on it,
   with preemption off, by the code that opens and closes one there -- an
   interrupt handler's among it, whose section, opened while none was,
   closes before the code it cut into goes on. */
Atomic section_open[MAX_CPUS];
Task* section_task[MAX_CPUS];
u32 section_features[MAX_CPUS];

/* Whose registers each CPU holds: a guest's number (hvarch's GuestFp), or
   0 -- nobody's, as after a section, whose values are nobody's to put
   back. */
Atomic guest_owner[MAX_CPUS];

/* Only a cached guest can be invalidated remotely. A task or section
   owns live registers exclusively on this CPU. */
struct alignas(64) Local
{
    hal::SimdLayout layouts[(u32)hal::SimdProfile::Count];
    Context* worker;
    u64 saved_xfd;
    Stats stats;
};
constinit Local local_state[MAX_CPUS] = {};

void transition(ulong cpu, Owner from, Owner to)
{
    if (unlikely(tp::on(tp::Id::SimdOwner)))
        tp::emit(tp::Id::SimdOwner, tp::SimdOwner{(u32)cpu, (u32)from, (u32)to});
}

Owner invalidate(ulong cpu)
{
    if (!guest_owner[cpu].get_relaxed())
        return Owner::Free;
    guest_owner[cpu].set(0);
    return Owner::Guest;
}
}

void publish(ulong cpu)
{
    auto& layouts = local_state[cpu].layouts;
    for (u32 i = 1; i < stdlib::array_size(layouts); i++)
        layouts[i] = hal::simd_layout((hal::SimdProfile)i);
}

u32 area_size(ulong cpu, hal::SimdProfile profile)
{
    if (cpu >= MAX_CPUS || (u32)profile >= (u32)hal::SimdProfile::Count)
        return 0;
    return local_state[cpu].layouts[(u32)profile].bytes;
}

u32 uniform_size(hal::SimdProfile profile)
{
    auto online = CpuTable::get_instance().get_running_cpus_no_lock();
    hal::SimdLayout common{};
    for (ulong i = 0; i < MAX_CPUS; i++)
    {
        if (!online.contains(i))
            continue;
        if (!area_size(i, profile))
            return 0;
        const auto& layout = local_state[i].layouts[(u32)profile];
        if (common.bytes && !(common == layout))
            return 0;
        common = layout;
    }
    return common.bytes;
}

Start create(hal::SimdProfile profile, CpuSet& requested, Context*& out)
{
    const CpuSet online = CpuTable::get_instance().get_running_cpus_no_lock();
    hal::SimdLayout chosen{};
    bool supported = false;
    CpuSet allowed;
    for (ulong i = 0; i < MAX_CPUS; i++)
    {
        if (!online.contains(i) || !area_size(i, profile))
            continue;
        supported = true;
        const auto& layout = local_state[i].layouts[(u32)profile];
        if (!chosen.bytes && requested.contains(i))
            chosen = layout;
    }
    if (!supported)
        return Start::Unsupported;
    if (!chosen.bytes)
        return Start::NoCpu;
    for (ulong i = 0; i < MAX_CPUS; i++)
        if (online.contains(i) && local_state[i].layouts[(u32)profile] == chosen)
            allowed |= CpuSet::one(i);
    requested &= allowed;

    auto* storage = new (mm::NO_THROW) u8[chosen.bytes + 63];
    if (!storage)
        return Start::NoMemory;
    out = new (mm::NO_THROW) Context{allowed, profile, chosen.bytes, storage};
    if (!out)
    {
        delete[] storage;
        return Start::NoMemory;
    }
    stdlib::mem_set(out->area(), 0, out->bytes);
    hal::simd_init(out->area());
    return Start::Ok;
}

void destroy(Context* ctx)
{
    if (!ctx)
        return;
    stdlib::mem_set(ctx->area(), 0, ctx->bytes);
    hal::compiler_barrier();
    delete[] ctx->storage;
    delete ctx;
}

CpuSet eligible(const Context* ctx)
{
    return ctx->eligible;
}

hal::SimdProfile profile(const Context* ctx)
{
    return ctx->profile;
}

bool busy(ulong cpu)
{
    // Guest entry already masks interrupts. A diagnostic caller may
    // migrate, so even a snapshot of the old CPU must be an atomic read.
    return cpu >= MAX_CPUS || section_open[cpu].get_relaxed()
        || __atomic_load_n(&local_state[cpu].worker, __ATOMIC_RELAXED) != nullptr;
}

const Stats& counters(ulong cpu)
{
    BUG_ON(cpu >= MAX_CPUS);
    return local_state[cpu].stats;
}

void switch_tasks(ulong cpu, Context* prev, Context* next)
{
    auto& local = local_state[cpu];
    BUG_ON(hal::is_interrupt_enabled() || section_open[cpu].get_relaxed()
        || __atomic_load_n(&local.worker, __ATOMIC_RELAXED) != prev);
    Owner from = prev ? Owner::Worker : invalidate(cpu);
    if (prev)
    {
        hal::simd_save(prev->profile, prev->area());
        local.stats.saves.inc();
        if (!next || prev->profile != next->profile)
            hal::simd_reset(prev->profile);
        if (prev->profile == hal::SimdProfile::Amx)
            hal::simd_release_tiles(local.saved_xfd);
    }
    if (next)
    {
        BUG_ON(!next->eligible.contains(cpu));
        if (next->profile == hal::SimdProfile::Amx)
            local.saved_xfd = hal::simd_acquire_tiles();
        hal::simd_restore(next->profile, next->area());
        local.stats.restores.inc();
    }
    __atomic_store_n(&local.worker, next, __ATOMIC_RELAXED);
    transition(cpu, from, next ? Owner::Worker : Owner::Free);
}

void setup_cpu(bool boot_cpu)
{
    long local = hal::simd_setup_cpu();
    /* Folded in: the CPUs of every machine this runs on are of one kind,
       but a section on any of them may use only what all of them have. A
       CPU coming up with less takes it away from the others' next ones. */
    for (;;)
    {
        long seen = common_features.get();
        long folded = (seen == FEATURES_UNSET) ? local : (seen & local);
        if (common_features.cmpxchg(folded, seen) == seen)
            break;
    }
    if (boot_cpu)
        klog(0, "simd: sections use%s%s%s%s%s%s", (local & hal::SIMD_SSE2) ? " SSE2" : "",
            (local & hal::SIMD_SSSE3) ? " SSSE3" : "", (local & hal::SIMD_AVX) ? " AVX" : "",
            (local & hal::SIMD_AVX2) ? " AVX2" : "", (local & hal::SIMD_NEON) ? " NEON" : "",
            local == 0 ? " nothing: no vector unit" : "");
}

u32 features()
{
    long seen = common_features.get();
    return (seen == FEATURES_UNSET) ? 0 : (u32)seen;
}

bool begin()
{
    u32 usable = features();
    if (usable == 0)
        return false;

    /* Preemption off before the CPU is read: from here the task stays on
       it, and no other task's code runs there until end(). */
    Task* task = preempt_disable_task();
    ulong irq = hal::irq_save();
    ulong cpu = CpuTable::get_instance().get_current_cpu_id();
    if (busy(cpu))
    {
        if (cpu < MAX_CPUS)
            local_state[cpu].stats.refusals.inc();
        hal::irq_restore(irq);
        preempt_enable_task(task);
        return false;
    }
    section_open[cpu].set(1);
    section_task[cpu] = task;
    section_features[cpu] = usable;
    hal::compiler_barrier();

    /* A guest's registers on this CPU are its own still -- its exit saved
       them -- but the CPU's are about to be this section's: its next entry
       here has to put them back. */
    transition(cpu, invalidate(cpu), Owner::Section);
    hal::simd_enter(usable);
    hal::irq_restore(irq);
    return true;
}

void end()
{
    ulong irq = hal::irq_save();
    ulong cpu = CpuTable::get_instance().get_current_cpu_id();
    BUG_ON(cpu >= MAX_CPUS || section_open[cpu].get() == 0);
    hal::simd_leave(section_features[cpu]);
    Task* task = section_task[cpu];
    hal::compiler_barrier();
    section_open[cpu].set(0);
    transition(cpu, Owner::Section, Owner::Free);
    hal::irq_restore(irq);
    preempt_enable_task(task);
}

bool guest_registers_are(ulong cpu, u64 id)
{
    return cpu < MAX_CPUS && id != 0 && (u64)guest_owner[cpu].get() == id;
}

void guest_registers_loaded(ulong cpu, u64 id)
{
    if (cpu >= MAX_CPUS || id == 0)
        return;
    /* A guest runs on one CPU at a time, so no load of its own races this;
       another guest's on one of those CPUs, or a section there, may put
       its own mark there meanwhile, which the compare-and-swap leaves. */
    for (ulong other = 0; other < MAX_CPUS; other++)
    {
        if (other != cpu && (u64)guest_owner[other].get() == id)
            guest_owner[other].cmpxchg(0, (long)id);
    }
    BUG_ON(busy(cpu));
    transition(cpu, guest_owner[cpu].get_relaxed() ? Owner::Guest : Owner::Free, Owner::Guest);
    local_state[cpu].stats.reloads.inc();
    guest_owner[cpu].set((long)id);
}

void guest_registers_lost(ulong cpu)
{
    if (cpu < MAX_CPUS)
        guest_owner[cpu].set(0);
}

}
}
