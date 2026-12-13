#include "its.h"

#include <kernel/interrupt.h>
#include <kernel/klog.h>
#include <kernel/panic.h>
#include <hal/context.h>
#include <hal/barrier.h>
#include <mm/new.h>
#include <mm/page_table.h>
#include <mm/memory_map.h>
#include <lib/stdlib.h>

namespace kernel
{

namespace
{

/* ITS register offsets */
const ulong GITS_CTLR = 0x0000;
const ulong GITS_TYPER = 0x0008;
const ulong GITS_CBASER = 0x0080;
const ulong GITS_CWRITER = 0x0088;
const ulong GITS_CREADR = 0x0090;
const ulong GITS_BASER0 = 0x0100;
const ulong GITS_TRANSLATER = 0x10040;

/* Redistributor LPI registers (RD_base) */
const ulong GICR_CTLR = 0x0000;
const ulong GICR_TYPER = 0x0008;
const ulong GICR_PROPBASER = 0x0070;
const ulong GICR_PENDBASER = 0x0078;

const u32 GITS_CTLR_ENABLED = 1;
const u32 GICR_CTLR_ENABLE_LPIS = 1;

/* Command opcodes */
const u64 CMD_SYNC_OP = 0x05;
const u64 CMD_MAPD_OP = 0x08;
const u64 CMD_MAPC_OP = 0x09;
const u64 CMD_MAPTI_OP = 0x0A;
const u64 CMD_INV_OP = 0x0C;

/* Cacheability/shareability attributes. The field *positions* differ between
   register families:
   - GITS_BASER / GITS_CBASER: InnerCache[61:59], Shareability[11:10]
   - GICR_PROPBASER / GICR_PENDBASER: InnerCache[9:7], Shareability[11:10]
   Both set Normal Inner WB write-allocate + Inner shareable. Mixing a
   shareable + non-cacheable encoding (the bug of using the BASER layout for
   PROPBASER) wedges the redistributor. */
const u64 BASER_CACHE_SHARE = (0x7ULL << 59) | (1ULL << 10);     /* BASER/CBASER */
const u64 REDIST_CACHE_SHARE = (0x7ULL << 7) | (1ULL << 10);     /* PROP/PENDBASER */

const u8 LPI_PRIORITY = 0xA0;

u32 read32(ulong a) { return *reinterpret_cast<volatile u32*>(a); }
void write32(ulong a, u32 v) { *reinterpret_cast<volatile u32*>(a) = v; }
u64 read64(ulong a) { return *reinterpret_cast<volatile u64*>(a); }
void write64(ulong a, u64 v) { *reinterpret_cast<volatile u64*>(a) = v; }

/* Keep the original mapping for rollback. Once a register or a command
   references the aligned address, the controller owns the pages for the
   rest of this boot, even if a later SYNC times out. */
class ItsPages final
{
public:
    ItsPages() = default;
    ItsPages(const ItsPages&) = delete;
    ItsPages& operator=(const ItsPages&) = delete;

    ~ItsPages()
    {
        if (base_ != nullptr)
            mm::unmap_free_pages(base_);
    }

    bool allocate(ulong bytes)
    {
        static constexpr ulong ALIGN = 0x10000;
        BUG_ON(base_ != nullptr);
        ulong base_phys;
        base_ = mm::alloc_map_pages(stdlib::size_in_pages(bytes + ALIGN - consts::PAGE_SIZE), &base_phys);
        if (!base_)
            return false;
        phys_ = stdlib::round_up(base_phys, ALIGN);
        va_ = (ulong)base_ + (phys_ - base_phys);
        stdlib::mem_set((void*)va_, 0, bytes);
        return true;
    }

    ulong phys() const { return phys_; }
    ulong va() const { return va_; }
    void publish() { base_ = nullptr; }

private:
    void* base_ = nullptr;
    ulong phys_ = 0;
    ulong va_ = 0;
};

}

bool Its::setup(ulong its_phys, ulong gicr_base, ulong gicr_size)
{
    its_base_ = mm::PageTable::get_instance().map_mmio_region(its_phys, 0x20000);
    if (its_base_ == 0)
        return false;
    its_phys_ = its_phys;

    u64 typer = read64(its_base_ + GITS_TYPER);
    event_id_bits_ = ((typer >> 8) & 0x1F) + 1;
    device_id_bits_ = ((typer >> 13) & 0x1F) + 1;
    itt_entry_size_ = ((typer >> 4) & 0xF) + 1;
    pta_ = (typer >> 19) & 1;

    klog(0, "Its: typer 0x%lX eventbits %lu devbits %lu itt-entsz %lu pta %lu",
        typer, (ulong)event_id_bits_, (ulong)device_id_bits_, (ulong)itt_entry_size_, (ulong)pta_);

    /* Config table covers all LPIs from 8192 up; size it to what we use.
       IDbits in PROPBASER counts total interrupt-id bits (incl. SPIs), so
       we cover LPI 8192 + MAX_LPIS; round the config table to a page. */
    static constexpr ulong PENDING_BYTES = 0x10000;
    static constexpr ulong QUEUE_BYTES = 0x10000;
    ItsPages config, pending, queue;
    if (!config.allocate(LPI_INT_ID_BASE + MAX_LPIS) ||
        !pending.allocate(PENDING_BYTES) || !queue.allocate(QUEUE_BYTES))
        return false;

    for (u32 i = 0; i < MAX_LPIS; i++)
        *reinterpret_cast<volatile u8*>(config.va() + i) = LPI_PRIORITY;
    asm volatile("dsb sy" ::: "memory");

    if (!enable_lpis_on_redist(gicr_base, gicr_size, config.phys(), pending.phys()))
        return false;
    lpi_config_va_ = config.va();
    config.publish();
    pending.publish();

    cmd_queue_bytes_ = QUEUE_BYTES;
    cmd_queue_va_ = queue.va();
    cmd_queue_phys_ = queue.phys();
    setup_command_queue();
    queue.publish();

    write32(its_base_ + GITS_CTLR, GITS_CTLR_ENABLED);

    /* Map the boot collection to this CPU's redistributor */
    boot_icid_ = 0;
    cmd_mapc(boot_icid_, boot_rd_base_, true);
    cmd_sync(boot_rd_base_);
    if (!wait_commands())
        return false;

    ready_ = true;
    klog(0, "Its: ready");
    return true;
}

bool Its::enable_lpis_on_redist(ulong gicr_base, ulong gicr_size, ulong prop_phys, ulong pend_phys)
{
    /* Find this CPU's redistributor (Aff match), like the GIC driver.
       For the BSP under QEMU virt this is the first frame. */
    ulong mpidr;
    asm volatile("mrs %0, mpidr_el1" : "=r"(mpidr));
    ulong aff = mpidr & 0xFFFFFF;

    /* gicr_base is physical; the redistributor lives in the premapped
       device GiB (phys < 1GiB on QEMU virt), so the device VA is
       KERNEL_SPACE_BASE + phys — the same mapping the GIC driver uses. */
    ulong gicr_va = mm::MemoryMap::KERNEL_SPACE_BASE + gicr_base;

    ulong rd = 0;
    for (ulong off = 0; off < gicr_size; off += 0x20000)
    {
        ulong base = gicr_va + off;
        u64 typer = read64(base + GICR_TYPER);
        if (((typer >> 32) & 0xFFFFFF) == aff)
        {
            rd = base;
            break;
        }
        if (typer & (1 << 4)) /* Last */
            break;
    }
    if (rd == 0)
        return false;

    // Finish all fallible allocations before publishing any DMA address.
    if (!provision_tables())
        return false;

    /* PROPBASER: config table phys + IDbits (total interrupt-id bits - 1).
       14 bits covers LPI ids up to 16383. */
    const u32 id_bits = 14;

    u64 propbaser = (prop_phys & 0x0000FFFFFFFFF000ULL) | REDIST_CACHE_SHARE |
                    (id_bits - 1);
    u64 pendbaser = (pend_phys & 0x0000FFFFFFFF0000ULL) | REDIST_CACHE_SHARE;

    write64(rd + GICR_PROPBASER, propbaser);
    write64(rd + GICR_PENDBASER, pendbaser);
    asm volatile("dsb sy" ::: "memory");

    u32 ctlr = read32(rd + GICR_CTLR);
    write32(rd + GICR_CTLR, ctlr | GICR_CTLR_ENABLE_LPIS);
    asm volatile("dsb sy" ::: "memory");

    /* RDbase for MAPC/SYNC: PTA=1 -> RD_base phys >> 16; PTA=0 -> processor
       number (0 for the boot CPU on QEMU virt). The phys is derived
       arithmetically: rd lives in the premapped device GiB, which
       virt_to_phys cannot walk (same reason its_phys_ is stored explicitly). */
    if (pta_)
    {
        ulong rd_phys = gicr_base + (rd - gicr_va);
        boot_rd_base_ = rd_phys >> 16;
    }
    else
    {
        boot_rd_base_ = 0;
    }

    klog(0, "Its: LPIs enabled on rd 0x%lX propbaser 0x%lX", rd, propbaser);
    return true;
}

bool Its::provision_tables()
{
    /* Walk GITS_BASER[0..7]; provision Device (type 1) and Collection
       (type 4) tables. Flat (single-level) tables sized generously. */
    static constexpr ulong BASERS = 8;
    ItsPages tables[BASERS];
    u64 values[BASERS] = {};
    for (ulong i = 0; i < BASERS; i++)
    {
        ulong reg = its_base_ + GITS_BASER0 + i * 8;
        u64 baser = read64(reg);
        u32 type = (baser >> 56) & 7;
        if (type != 1 && type != 4)
            continue;

        u32 entry_size = ((baser >> 48) & 0x1F) + 1;

        /* Page size: force 64KiB (bits[9:10] = 0b10) for simplicity */
        u64 page_size_sel = 2ULL << 8;
        ulong page_bytes = 0x10000;

        /* Entries: the device table is indexed by the PCI RID (device_id);
           for QEMU virt bus 0 that fits in ~256 entries. Cap it well under
           the page allocator's 128-contiguous-page limit (a 64KiB-page
           table of a few pages). */
        ulong max_entries = (type == 1) ? 4096 : 256;
        ulong id_entries = (type == 1) ? (1UL << (device_id_bits_ > 12 ? 12 : device_id_bits_)) : 256;
        ulong entries = id_entries < max_entries ? id_entries : max_entries;
        ulong table_bytes = entries * entry_size;
        ulong pages = (table_bytes + page_bytes - 1) / page_bytes;
        if (pages == 0)
            pages = 1;

        ItsPages& table = tables[i];
        if (!table.allocate(pages * page_bytes))
            return false;

        values[i] = (1ULL << 63) |            /* Valid */
                  ((u64)type << 56) |
                  ((u64)(entry_size - 1) << 48) |
                  BASER_CACHE_SHARE |
                  page_size_sel |
                  (table.phys() & 0x0000FFFFFFFFF000ULL) |
                  (u64)(pages - 1);
    }

    // All tables have been zeroed before the controller sees their bases.
    hal::dma_wmb();
    for (ulong i = 0; i < BASERS; i++)
    {
        const u64 val = values[i];
        if (!val)
            continue;
        const ulong reg = its_base_ + GITS_BASER0 + i * 8;
        const ulong type = (val >> 56) & 7;
        const ulong entry_size = ((val >> 48) & 0x1F) + 1;
        const ulong pages = (val & 0xFF) + 1;
        write64(reg, val);
        tables[i].publish();
        u64 readback = read64(reg);
        klog(0, "Its: baser[%lu] type %lu entsz %lu pages %lu -> 0x%lX",
            (ulong)i, (ulong)type, (ulong)entry_size, pages, readback);
    }
    return true;
}

void Its::setup_command_queue()
{
    u64 cbaser = (cmd_queue_phys_ & 0x0000FFFFFFFFF000ULL) |
                 BASER_CACHE_SHARE |
                 (1ULL << 63) |               /* Valid */
                 (u64)((cmd_queue_bytes_ / 0x1000) - 1);
    write64(its_base_ + GITS_CBASER, cbaser);
    write64(its_base_ + GITS_CWRITER, 0);
    cmd_write_off_ = 0;
}

void Its::post_command(const u64 cmd[4])
{
    volatile u64* slot = reinterpret_cast<volatile u64*>(cmd_queue_va_ + cmd_write_off_);
    slot[0] = cmd[0];
    slot[1] = cmd[1];
    slot[2] = cmd[2];
    slot[3] = cmd[3];
    asm volatile("dsb sy" ::: "memory");

    cmd_write_off_ = (cmd_write_off_ + 32) % cmd_queue_bytes_;
    write64(its_base_ + GITS_CWRITER, cmd_write_off_);
}

bool Its::wait_commands()
{
    /* Command processed when CREADR catches up to CWRITER */
    for (ulong spin = 0; spin < 1000000; spin++)
    {
        if (read64(its_base_ + GITS_CREADR) == cmd_write_off_)
            return true;
        asm volatile("yield");
    }
    klog(0, "Its: command queue stall (creadr 0x%lX cwriter 0x%lX)",
        read64(its_base_ + GITS_CREADR), cmd_write_off_);
    return false;
}

void Its::cmd_mapd(u32 device_id, u64 itt_phys, u32 size_bits, bool valid)
{
    u64 cmd[4] = {0, 0, 0, 0};
    cmd[0] = CMD_MAPD_OP | ((u64)device_id << 32);
    cmd[1] = (size_bits - 1) & 0x1F;
    cmd[2] = (itt_phys & 0x0000FFFFFFFFFF00ULL) | (valid ? (1ULL << 63) : 0);
    post_command(cmd);
}

void Its::cmd_mapc(u16 icid, u64 rd_base, bool valid)
{
    u64 cmd[4] = {0, 0, 0, 0};
    cmd[0] = CMD_MAPC_OP;
    cmd[2] = ((u64)icid) | (rd_base << 16) | (valid ? (1ULL << 63) : 0);
    post_command(cmd);
}

void Its::cmd_mapti(u32 device_id, u32 event_id, u32 lpi_int_id, u16 icid)
{
    u64 cmd[4] = {0, 0, 0, 0};
    cmd[0] = CMD_MAPTI_OP | ((u64)device_id << 32);
    cmd[1] = (u64)event_id | ((u64)lpi_int_id << 32);
    cmd[2] = (u64)icid;
    post_command(cmd);
}

void Its::cmd_inv(u32 device_id, u32 event_id)
{
    u64 cmd[4] = {0, 0, 0, 0};
    cmd[0] = CMD_INV_OP | ((u64)device_id << 32);
    cmd[1] = (u64)event_id;
    post_command(cmd);
}

void Its::cmd_sync(u64 rd_base)
{
    u64 cmd[4] = {0, 0, 0, 0};
    cmd[0] = CMD_SYNC_OP;
    cmd[2] = rd_base << 16;
    post_command(cmd);
}

bool Its::map_device(u32 device_id, u32 num_events)
{
    if (!ready_ || num_events == 0 || static_cast<u64>(num_events) > (1ULL << event_id_bits_))
        return false;

    stdlib::AutoLock devices_lock(device_lock_);
    DeviceEntry* entry = nullptr;
    for (auto& device : devices_)
    {
        if (device.event_bits != 0 && device.device_id == device_id)
        {
            if (num_events > (1ULL << device.event_bits))
                return false;
            if (device.mapped)
                return true;
            entry = &device;
            break;
        }
        if (entry == nullptr && device.event_bits == 0)
            entry = &device;
    }
    if (entry == nullptr)
        return false;

    ItsPages itt;
    u32 bits = 1;
    if (entry->event_bits == 0)
    {
        while ((1ULL << bits) < num_events)
            bits++;
        const ulong bytes = stdlib::max<ulong>((1UL << bits) * itt_entry_size_, 256);
        if (!itt.allocate(bytes))
            return false;
    }

    /* A timed-out batch still belongs to the ITS. Keep its ITT and wait
       for the same SYNC on retry, without replacing the device mapping. */
    stdlib::AutoLock commands(command_lock_);
    if (!wait_commands())
        return false;
    if (entry->event_bits == 0)
    {
        entry->event_bits = bits;
        entry->device_id = device_id;
        entry->itt_phys = itt.phys();
        itt.publish();
        cmd_mapd(device_id, entry->itt_phys, entry->event_bits, true);
        cmd_sync(boot_rd_base_);
        if (!wait_commands())
            return false;
    }
    entry->mapped = true;
    klog(0, "Its: mapped device 0x%lX itt 0x%lX eventbits %u",
        (ulong)device_id, entry->itt_phys, entry->event_bits);
    return true;
}

u32 Its::alloc_lpi()
{
    if (next_lpi_ >= MAX_LPIS)
        return 0;
    return LPI_INT_ID_BASE + next_lpi_++;
}

namespace
{

/* What a parked LPI is given (Its::park_event) */
class ParkedLpi final : public InterruptHandler
{
public:
    void on_interrupt_register(u8 irq, u8 vector) override
    {
        (void)irq;
        (void)vector;
    }

    InterruptHandlerFn get_handler_fn() override
    {
        return nullptr;
    }

    void on_interrupt(Context* ctx) override
    {
        (void)ctx;
    }
};

ParkedLpi& parked_lpi()
{
    static ParkedLpi parked;
    return parked;
}

}

u32 Its::map_event(u32 device_id, u32 event_id, InterruptHandler& handler,
    u64& msi_addr)
{
    msi_addr = 0;
    if (!ready_)
        return 0;

    stdlib::AutoLock lock(command_lock_);
    for (u32 slot = 0; slot < next_lpi_; slot++)
    {
        LpiHandler& h = lpi_handlers_[slot];
        InterruptHandler* old = __atomic_load_n(&h.handler, __ATOMIC_ACQUIRE);
        if (h.device_id != device_id || h.event_id != event_id)
            continue;
        /* A null handler here is a submitted MAPTI whose SYNC timed out.
           It owns this LPI. Publish the binding when the queue drains. */
        if (old != &parked_lpi() && (old != nullptr || !wait_commands()))
            return 0;
        __atomic_store_n(&h.handler, &handler, __ATOMIC_RELEASE);
        msi_addr = its_phys_ + GITS_TRANSLATER;
        handler.on_interrupt_register(0, 0);
        return event_id;
    }

    if (!wait_commands())
        return 0;
    u32 lpi = alloc_lpi();
    if (lpi == 0)
    {
        klog(0, "Its: out of LPIs");
        return 0;
    }

    u32 slot = lpi - LPI_INT_ID_BASE;
    lpi_handlers_[slot].device_id = device_id;
    lpi_handlers_[slot].event_id = event_id;
    /* Enable this LPI in the config table + invalidate the cached copy */
    *reinterpret_cast<volatile u8*>(lpi_config_va_ + slot) = LPI_PRIORITY | 1;
    asm volatile("dsb sy" ::: "memory");

    cmd_mapti(device_id, event_id, lpi, boot_icid_);
    cmd_inv(device_id, event_id);
    cmd_sync(boot_rd_base_);
    if (!wait_commands())
        return 0;
    __atomic_store_n(&lpi_handlers_[slot].handler, &handler, __ATOMIC_RELEASE);

    /* The device DMA-writes the event_id to the ITS translate register; hand
       back its PHYSICAL address. (virt_to_phys can't resolve its_base_: it lives
       in the 1GiB device block, not 4K PTEs, so use the stored phys base.) */
    msi_addr = its_phys_ + GITS_TRANSLATER;

    handler.on_interrupt_register((u8)0, (u8)0);

    klog(0, "Its: event dev 0x%lX ev %lu -> lpi %lu addr 0x%lX",
        (ulong)device_id, (ulong)event_id, (ulong)lpi, msi_addr);
    return event_id; /* MSI data = event_id */
}

void Its::park_event(u32 device_id, u32 event_id)
{
    stdlib::AutoLock lock(command_lock_);
    for (u32 slot = 0; slot < next_lpi_; slot++)
    {
        LpiHandler& h = lpi_handlers_[slot];
        if (__atomic_load_n(&h.handler, __ATOMIC_ACQUIRE) == nullptr ||
            h.device_id != device_id || h.event_id != event_id)
            continue;

        __atomic_store_n(&h.handler, static_cast<InterruptHandler*>(&parked_lpi()), __ATOMIC_RELEASE);
        return;
    }
}

bool Its::rebind_event(u32 device_id, u32 event_id, InterruptHandler& handler)
{
    stdlib::AutoLock lock(command_lock_);
    for (u32 slot = 0; slot < next_lpi_; slot++)
    {
        LpiHandler& h = lpi_handlers_[slot];
        if (__atomic_load_n(&h.handler, __ATOMIC_ACQUIRE) == nullptr ||
            h.device_id != device_id || h.event_id != event_id)
            continue;

        if (__atomic_load_n(&h.handler, __ATOMIC_ACQUIRE) != &parked_lpi())
            return false;
        __atomic_store_n(&h.handler, &handler, __ATOMIC_RELEASE);
        return true;
    }

    return false;
}

void Its::handle_lpi(u32 int_id)
{
    u32 slot = int_id - LPI_INT_ID_BASE;
    if (slot >= MAX_LPIS)
        return;

    /* Read once: rebind_event may be changing it */
    InterruptHandler* handler = __atomic_load_n(&lpi_handlers_[slot].handler, __ATOMIC_ACQUIRE);
    if (handler != nullptr)
        handler->on_interrupt(nullptr);
}

}
