#include <mm/page_table.h>
#include <mm/memory_map.h>

#include <kernel/klog.h>
#include <hal/mmu.h>

#include "cpuid.h"

namespace kernel
{

namespace mm
{

/* The x86 bootstrap linear map: defined in an arch TU so other
   architectures supply their own BuiltinPageTable::setup (see
   arch/arm64/builtin_pt.cpp). */

namespace
{

/* CPUID.80000001H:EDX[26] -- PDPE1GB: a PDPT entry may carry the page-size
   bit and map a 1GiB page on its own. Every x86-64 part since Barcelona and
   Nehalem has it; QEMU's default model does not advertise it, so the
   fallback below is a path that gets exercised rather than a theoretical
   one. */
bool cpu_has_giant_pages()
{
    static const u32 EXTENDED_LEAF_BASE = 0x80000000;
    static const u32 EXTENDED_FEATURE_LEAF = 0x80000001;
    static const u32 PDPE1_GB_BIT = 26;

    if (cpuid(EXTENDED_LEAF_BASE).eax < EXTENDED_FEATURE_LEAF)
        return false;

    return (cpuid(EXTENDED_FEATURE_LEAF).edx & (1U << PDPE1_GB_BIT)) != 0;
}

}

bool BuiltinPageTable::setup()
{
    /* The whole 4GB range is mapped write-back: MTRRs keep MMIO holes
       (LAPIC, IOAPIC, PCI) uncached on real hardware. Setting PCD here
       would run the entire kernel uncached on bare metal. */

    /* Four PDPT entries, each a page directory of 512 2MiB pages: 4GiB.
       That is the whole extent of the bootstrap map, and therefore the
       ceiling on the RAM the page allocator can take (see get_mapped_limit). */
    static const ulong KERNEL_MAP_SIZE = 4 * consts::GB;

    //Map first 4GB of kernel address space
    auto& p4_entry = p4_page_.entry[256];

    p4_entry.set_address(virt_to_phys((ulong)&p3_kernel_page_[0]));
    p4_entry.set_writable();
    p4_entry.set_present();

    ulong addr = MemoryMap::KERNEL_SPACE_BASE;
    for (size_t i = 0; i < 4; i++)
    {
        auto& p3_entry = p3_kernel_page_[0].entry[i];
        auto& p2_page = p2_kernel_page_[i];

        p3_entry.set_address(virt_to_phys((ulong)&p2_page));
        p3_entry.set_writable();
        p3_entry.set_present();

        for (size_t j = 0; j < 512; j++)
        {
            auto& p2_entry = p2_page.entry[j];

            p2_entry.set_address(virt_to_phys(addr));
            p2_entry.set_writable();
            p2_entry.set_huge();
            p2_entry.set_present();
            hal::tlb_flush_page(phys_to_virt(addr));

            addr += (2 * consts::MB);
        }
    }

    mapped_limit_ = KERNEL_MAP_SIZE;

    //Map first 4GB of user address space

    auto& p4_entry2 = p4_page_.entry[0];

    p4_entry2.set_address(virt_to_phys((ulong)&p3_user_page_));
    p4_entry2.set_writable();
    p4_entry2.set_present();

    addr = 0;
    for (size_t i = 0; i < 4; i++)
    {
        auto& p3_entry = p3_user_page_.entry[i];
        auto& p2_page = p2_user_page_[i];

        p3_entry.set_address(virt_to_phys((ulong)&p2_page));
        p3_entry.set_writable();
        p3_entry.set_present();
        hal::tlb_flush_page((ulong)&p2_page);

        for (size_t j = 0; j < 512; j++)
        {
            auto& p2_entry = p2_page.entry[j];

            p2_entry.set_address(virt_to_phys(addr));
            p2_entry.set_writable();
            p2_entry.set_huge();
            p2_entry.set_present();
            hal::tlb_flush_page(phys_to_virt(addr));

            addr += (2 * consts::MB);
        }
    }

    p2_user_page_[0].entry[0].value = 0;
    hal::tlb_flush_page(0);

    return true;
}

void BuiltinPageTable::map_high_ram()
{
    const ulong ram_end = MemoryMap::get_instance().get_usable_ram_end();
    if (ram_end > mapped_limit_ && !cpu_has_giant_pages())
    {
        klog(0, "mm: no 1GiB page support, RAM above 0x%lX stays unusable", mapped_limit_);
        return;
    }
    extend_high_ram(ram_end);
}

}
}
