#include "percpu.h"
#include "asm.h"

#include <kernel/cpu.h>
#include <kernel/panic.h>

namespace kernel
{

namespace
{

const u32 GS_BASE_MSR = 0xC0000101; /* IA32_GS_BASE */

/* Zero-initialised, which is exactly the "not set up" encoding. Shared by
   every CPU that has not published yet; nothing is ever written to it. */
PerCpuData boot_slot;

PerCpuData slot[MAX_CPUS];

}

void per_cpu_setup_boot()
{
    write_msr(GS_BASE_MSR, (ulong)&boot_slot);
}

void per_cpu_publish(ulong index)
{
    if (BUG_ON(index >= MAX_CPUS))
        return;

    slot[index].index_plus_one = index + 1;
    write_msr(GS_BASE_MSR, (ulong)&slot[index]);
}

}
