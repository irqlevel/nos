#pragma once

#include <kernel/cpu_set.h>

namespace kernel
{

/* Filled by the BSP while parsing the MADT and immutable thereafter. The
   hot path reads the logical index from GS. Only bring-up and the SRAT
   reader need a reverse lookup. Never put a broadcast ID in the map. */
class ApicMap
{
public:
    static void begin(u32 bsp)
    {
        bsp_ = bsp;
        count_ = 0;
    }

    static bool add(u32 id)
    {
        if (id == ~0U || index(id) != MAX_CPUS)
            return false;
        /* Reserve room for the BSP even when it comes last. */
        if (count_ == MAX_CPUS ||
            (count_ == MAX_CPUS - 1 && id != bsp_ && index(bsp_) == MAX_CPUS))
            return false;
        if (id == bsp_)
        {
            for (ulong i = count_; i > 0; i--)
                ids_[i] = ids_[i - 1];
            ids_[0] = id;
        }
        else
            ids_[count_] = id;
        count_++;
        return true;
    }

    static ulong index(u32 id)
    {
        for (ulong cpu = 0; cpu < count_; cpu++)
            if (ids_[cpu] == id)
                return cpu;
        return MAX_CPUS;
    }

    static u32 id(ulong cpu) { return cpu < count_ ? ids_[cpu] : ~0U; }
    static ulong count() { return count_; }

    static bool needs_x2apic()
    {
        for (ulong cpu = 0; cpu < count_; cpu++)
            if (ids_[cpu] >= 255)
                return true;
        return false;
    }

private:
    static inline u32 ids_[MAX_CPUS];
    static inline u32 bsp_;
    static inline ulong count_;
};

}
