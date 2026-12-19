#pragma once

#include <kernel/cpu_set.h>

#include <hal/irqchip.h>
#include <include/types.h>

namespace kernel
{

namespace mm
{

/* The CPUs the heap keeps a cache for -- AllocatorImpl's in front of the
   pools, PageAllocatorImpl's in front of its kept blocks. */
static constexpr size_t CACHE_CPUS = kernel::MAX_CPUS;

/* This CPU's index into the heap's per-CPU caches; false while it cannot
   yet say which CPU it is -- on x86 a CPU learns that from its local APIC
   until it has published its per-CPU slot, and there is no APIC to ask
   before the ACPI tables are read, which the heap's first allocations
   precede -- or for an index past the caches. A task moved to another CPU
   after this reads the wrong cache, which that cache's lock keeps as safe
   as the right one. */
static inline bool cache_cpu(ulong& cpu)
{
    if (!hal::irq_chip_ready())
        return false;

    cpu = hal::get_current_cpu_hw_id();
    return cpu < CACHE_CPUS;
}

}
}
