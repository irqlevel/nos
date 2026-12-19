#include "page_allocator.h"
#include "page_table.h"

#include <include/const.h>
#include <kernel/panic.h>
#include <kernel/klog.h>
#include <kernel/cpu.h>
#include <kernel/parameters.h>
#include <lib/list_entry.h>

namespace kernel
{

namespace mm
{

FixedPageAllocator::FixedPageAllocator()
    : page_count_(0)
{
}

FixedPageAllocator::~FixedPageAllocator()
{
    klog(0, "0x%p dtor", this);
}

bool FixedPageAllocator::setup(ulong start, ulong end, ulong page_count)
{
    page_count_ = page_count;
    ulong block_size = page_count * consts::PAGE_SIZE;

    klog(0, "0x%p start 0x%lX end 0x%lX pages %lu", this, start, end, page_count_);
    return va_alloc_.setup(start, end, block_size);
}

void* FixedPageAllocator::alloc()
{
    auto& pt = PageTable::get_instance();
    BUG_ON(page_count_ > MAX_PAGE_COUNT);
    Page* pages[MAX_PAGE_COUNT];

    for (size_t i = 0; i < page_count_; i++)
    {
        pages[i] = pt.alloc_page();
        if (pages[i] == 0)
        {
            for (size_t j = 0; j < i; j++)
                pt.free_page(pages[j]);
            return nullptr;
        }
    }

    ulong va = va_alloc_.alloc();
    if (va == 0)
    {
        for (size_t i = 0; i < page_count_; i++)
            pt.free_page(pages[i]);
        return nullptr;
    }

    if (!pt.map_pages(va, pages, page_count_))
    {
        /* Remote CPUs may have cached translations from the prefix map_pages
           rolled back (it only invalidates locally); flush everywhere before
           the VA block and the pages become reusable -- the pages too, which
           used to go back first. */
        kernel::CpuTable::get_instance().invalidate_tlb_range(va, page_count_);
        for (size_t i = 0; i < page_count_; i++)
            pt.free_page(pages[i]);
        va_alloc_.free(va);
        return nullptr;
    }

    return (void*)va;
}

void* FixedPageAllocator::map(Page* pages)
{
    ulong va = va_alloc_.alloc();
    if (va == 0)
    {
        return nullptr;
    }

    auto& pt = PageTable::get_instance();
    if (!pt.map_contiguous_pages(va, pages, page_count_))
    {
        /* See Alloc: shoot down remote TLBs before reusing the VA. */
        kernel::CpuTable::get_instance().invalidate_tlb_range(va, page_count_);
        va_alloc_.free(va);
        return nullptr;
    }

    return (void*)va;
}

void* FixedPageAllocator::map_phys(ulong* phys_addrs, size_t count)
{
    BUG_ON(count == 0 || count > page_count_);

    ulong va = va_alloc_.alloc();
    if (va == 0)
    {
        return nullptr;
    }

    auto& pt = PageTable::get_instance();
    if (!pt.map_phys_pages(va, phys_addrs, count))
    {
        /* See Alloc: shoot down remote TLBs before reusing the VA. */
        kernel::CpuTable::get_instance().invalidate_tlb_range(va, count);
        va_alloc_.free(va);
        return nullptr;
    }

    return (void*)va;
}

bool FixedPageAllocator::unmap(void* addr, size_t count)
{
    if (!va_alloc_.contains((ulong)addr))
        return false;

    BUG_ON(count == 0 || count > page_count_);

    PageTable::get_instance().unmap_pages((ulong)addr, count);

    kernel::CpuTable::get_instance().invalidate_tlb_range((ulong)addr, count);
    va_alloc_.free((ulong)addr);
    return true;
}

bool FixedPageAllocator::free(void* addr)
{
    if (!va_alloc_.contains((ulong)addr))
        return false;

    unmap_and_free((ulong)addr);
    va_alloc_.free((ulong)addr);
    return true;
}

/* A block's pages unmapped and given back, in that order with every CPU's
   TLB flushed between the two: a page is nobody else's while any CPU can
   still reach it through this block's address (PageTable::unmap_pages). */
void FixedPageAllocator::unmap_and_free(ulong va)
{
    auto& pt = PageTable::get_instance();
    BUG_ON(page_count_ > PageTable::MAX_DMA_CONTIGUOUS_PAGES);
    Page* frames[MAX_PAGE_COUNT];

    for (ulong done = 0; done < page_count_;)
    {
        const ulong count = stdlib::min<ulong>(MAX_PAGE_COUNT, page_count_ - done);
        pt.unmap_pages(va + done * consts::PAGE_SIZE, count, frames);
        kernel::CpuTable::get_instance().invalidate_tlb_range(va + done * consts::PAGE_SIZE, count);
        pt.free_pages(frames, count);
        done += count;
    }
}

bool FixedPageAllocator::contains(void* addr)
{
    return va_alloc_.contains((ulong)addr);
}

bool FixedPageAllocator::free_keeping_va(void* addr)
{
    if (!va_alloc_.contains((ulong)addr))
        return false;

    unmap_and_free((ulong)addr);
    return true;
}

void FixedPageAllocator::free_va(void* addr)
{
    va_alloc_.free((ulong)addr);
}

PageAllocatorImpl::PageAllocatorImpl()
{
}

/* Keep the general heap's usual size, but budget VA for *all* the
   classes that take it, including large DMA. Leave the final, aligned
   large-map window intact. Check this before installing any mappings. */
ulong PageAllocatorImpl::class_bytes(ulong start, ulong free_pages, ulong frame_bytes)
{
    static constexpr ulong LARGE_BLOCK = PageTable::MAX_LARGE_MAP_PAGES * consts::PAGE_SIZE;
    static constexpr ulong LIMIT = PageTable::IMAGE_WINDOW_END - LARGE_BLOCK_COUNT * LARGE_BLOCK;
    static_assert(LIMIT % LARGE_BLOCK == 0, "room to round the last window up");
    if (start >= LIMIT || frame_bytes >= LIMIT - start || free_pages > BuiltinPageTable::PHYS_LIMIT / consts::PAGE_SIZE)
        return 0;

    const ulong room = (LIMIT - start - frame_bytes) / (PAGE_LOG_LIMIT + LARGE_DMA_LOGS);
    /* One block for alignment, one for the bitmap, one for the caller. */
    const ulong minimum = 3 * PageTable::MAX_DMA_CONTIGUOUS_PAGES * consts::PAGE_SIZE;
    if (room < minimum)
        return 0;
    const ulong heap_bytes = ((7 * free_pages) / 10) * consts::PAGE_SIZE;
    return stdlib::min(room, stdlib::max(heap_bytes / PAGE_LOG_LIMIT, minimum));
}

bool PageAllocatorImpl::setup()
{
    auto& pt = PageTable::get_instance();
    const ulong free_pages_count = pt.get_free_pages_count();
    if (free_pages_count == 0)
        return false;

    const ulong start_address = pt.get_va_end();
    /* The 4 KiB class also holds the permanent network frame pool. */
    const ulong frame_bytes = Parameters::get_instance().get_net_frame_count() * consts::PAGE_SIZE;
    const ulong size_per_balloc = class_bytes(start_address, free_pages_count, frame_bytes);
    if (size_per_balloc == 0)
    {
        klog(0, "mm: no space for heap and DMA windows at 0x%lX (%lu pages free)", start_address, free_pages_count);
        return false;
    }
    const ulong end_address = start_address + frame_bytes + size_per_balloc * stdlib::array_size(fixed_pg_alloc_);

    klog(0, "setup 0x%p start 0x%lX end 0x%lX free pages %lu", this, start_address, end_address, free_pages_count);

    for (size_t i = 0; i < stdlib::array_size(fixed_pg_alloc_); i++)
    {
        const ulong start = start_address + i * size_per_balloc + (i == 0 ? 0 : frame_bytes);
        const ulong end = start_address + (i + 1) * size_per_balloc + frame_bytes;
        const ulong block_size = (1UL << i) * consts::PAGE_SIZE;
        if (!fixed_pg_alloc_[i].setup(stdlib::round_up(start, block_size), end, block_size / consts::PAGE_SIZE))
        {
            return false;
        }
    }

    /* Large DMA gets classes of its own, so the general heap and its caches
       keep their old bounds. */
    for (size_t i = 0; i < LARGE_DMA_LOGS; i++)
    {
        const size_t log = i + PAGE_LOG_LIMIT;
        const ulong start = end_address + i * size_per_balloc;
        const ulong block_size = (1UL << log) * consts::PAGE_SIZE;
        const ulong end = start + size_per_balloc;
        const ulong aligned = stdlib::round_up(start, block_size);
        if (!large_dma_pg_alloc_[i].setup(aligned, end, block_size / consts::PAGE_SIZE))
            return false;
    }
    const ulong large_dma_end = end_address + LARGE_DMA_LOGS * size_per_balloc;

    /* The large runs get a window of their own, past the blocks' */
    const ulong large_block = PageTable::MAX_LARGE_MAP_PAGES * consts::PAGE_SIZE;
    const ulong large_start = stdlib::round_up(large_dma_end, large_block);
    const ulong large_end = large_start + LARGE_BLOCK_COUNT * large_block;

    BUG_ON(large_end > PageTable::IMAGE_WINDOW_END);

    if (!large_pg_alloc_.setup(large_start, large_end, PageTable::MAX_LARGE_MAP_PAGES))
    {
        return false;
    }

    set_kept_limits(free_pages_count);

    /* Nothing held back yet: the addresses the quarantine holds are of the
       allocators set up above */
    static_assert(sizeof(quarantine_) / sizeof(quarantine_[0]) == sizeof(fixed_pg_alloc_) / sizeof(fixed_pg_alloc_[0]),
        "a quarantine a size");
    for (size_t i = 0; i < stdlib::array_size(quarantine_); i++)
    {
        Quarantine& q = quarantine_[i];
        stdlib::AutoLock lock(q.lock);
        q.next = 0;
        q.count = 0;
        q.limit = stdlib::min<ulong>(QUARANTINE, fixed_pg_alloc_[i].block_count() / 2);
    }
    heap_check_ = Parameters::get_instance().is_heap_check();
    if (heap_check_)
        klog(0, "mm: heapcheck=on: a freed block of the heap is unmapped, nothing kept, its address held back for "
            "%lu frees of its size, or for as many as half the size's addresses", QUARANTINE);

    return true;
}

PageAllocatorImpl::~PageAllocatorImpl()
{
    klog(0, "0x%p dtor", this);
}

size_t PageAllocatorImpl::footprint(size_t num_pages)
{
    if (num_pages == 0)
        return 0;

    /* As alloc picks the class, by the count of leading zeros */
    size_t log = stdlib::log2_clz(num_pages);
    if (log >= PAGE_LOG_LIMIT)
        return 0;
    return (static_cast<size_t>(1) << log) * consts::PAGE_SIZE;
}

void* PageAllocatorImpl::alloc(size_t num_pages, bool zero)
{
    BUG_ON(num_pages == 0);

    size_t log = stdlib::log2(num_pages);
    if (log >= stdlib::array_size(fixed_pg_alloc_))
        return nullptr;

    /* Zeroed when asked, as a block of fresh pages always is: whoever had
       it last wrote into it, and a caller of mm::alloc may count on what
       the page allocator has always handed out */
    void* kept = take_kept(log);
    if (kept != nullptr)
    {
        if (zero)
            stdlib::mem_set(kept, 0, (1UL << log) * consts::PAGE_SIZE);
        return kept;
    }

    void* block = fixed_pg_alloc_[log].alloc();
    /* No page, or no VA of this size: what the caches hold may be both */
    if (block == nullptr && trim())
        block = fixed_pg_alloc_[log].alloc();
    return block;
}

void PageAllocatorImpl::free(void* addr)
{
    size_t log;
    if (!class_of(addr, log))
        PANIC("Can't free addr 0x%p", addr);

    if (heap_check_)
    {
        release_quarantined(log, addr);
        return;
    }
    if (!keep(log, addr))
        release(addr);
}

/* heapcheck=on's free: the block's pages given back and every CPU's
   translation of it gone now, its address only once QUARANTINE more of its
   size have gone the same way -- until then nothing maps it, and a read or
   a write through it faults where it is made. Called as Free is, with no
   spin lock held: the unmap shoots down every other CPU's TLB. */
void PageAllocatorImpl::release_quarantined(size_t log, void* addr)
{
    if (!fixed_pg_alloc_[log].free_keeping_va(addr))
        PANIC("Can't free addr 0x%p", addr);

    /* The address that leaves the quarantine as this one joins it: the
       oldest held, or this one itself where the size holds none back */
    ulong oldest = reinterpret_cast<ulong>(addr);
    {
        Quarantine& q = quarantine_[log];
        stdlib::AutoLock lock(q.lock);
        if (q.limit != 0)
        {
            if (q.count == q.limit)
                oldest = q.held[q.next];
            else
            {
                oldest = 0;
                q.count++;
            }
            q.held[q.next] = reinterpret_cast<ulong>(addr);
            q.next = (q.next + 1) % q.limit;
        }
    }
    if (oldest != 0)
        fixed_pg_alloc_[log].free_va(reinterpret_cast<void*>(oldest));
}

FixedPageAllocator& PageAllocatorImpl::dma_pg_alloc(size_t log)
{
    BUG_ON(log >= DMA_PAGE_LOG_LIMIT);
    if (log < PAGE_LOG_LIMIT)
        return fixed_pg_alloc_[log];
    return large_dma_pg_alloc_[log - PAGE_LOG_LIMIT];
}

bool PageAllocatorImpl::class_of(void* addr, size_t& log)
{
    for (size_t i = 0; i < DMA_PAGE_LOG_LIMIT; i++)
    {
        if (dma_pg_alloc(i).contains(addr))
        {
            log = i;
            return true;
        }
    }
    return false;
}

void PageAllocatorImpl::release(void* addr)
{
    size_t log;
    if (!class_of(addr, log) || !dma_pg_alloc(log).free(addr))
        PANIC("Can't free addr 0x%p", addr);
}

PageAllocatorImpl::CpuKept* PageAllocatorImpl::this_cpu_kept(size_t log)
{
    ulong cpu;
    if (log >= CPU_KEPT_LOGS || !cache_cpu(cpu))
        return nullptr;
    return &cpu_kept_blocks_[cpu];
}

bool PageAllocatorImpl::keep(size_t log, void* ptr)
{
    BUG_ON(log >= stdlib::array_size(kept_blocks_));
    Kept* block = static_cast<Kept*>(ptr);

    /* A kept block carries the mark, and take_kept clears it on the way
       out: one that has it now is kept already -- a second free -- or its
       owner wrote those very words, so the mark only says where to look */
    if (block->mark == KEPT_MARK && is_kept(log, block))
        PANIC("Double free of 0x%p", ptr);

    CpuKept* cpu = this_cpu_kept(log);
    if (cpu == nullptr)
        return keep_shared(log, block);

    Kept* spill[CPU_KEPT_MAX];
    ulong spilled = 0;
    bool cached = false;
    {
        stdlib::AutoLock lock(cpu->lock);
        CpuKeptSize& size = cpu->sizes[log];
        if (size.limit != 0)
        {
            if (size.count >= size.limit)
            {
                /* The older half: the newer is likelier still in this
                   CPU's data cache */
                spilled = (size.limit + 1) / 2;
                for (ulong i = 0; i < spilled; i++)
                    spill[i] = size.blocks[i];
                for (ulong i = spilled; i < size.count; i++)
                    size.blocks[i - spilled] = size.blocks[i];
                size.count -= spilled;
            }
            block->mark = KEPT_MARK;
            size.blocks[size.count++] = block;
            cached = true;
        }
    }
    if (!cached)
        return keep_shared(log, block);

    /* With this CPU's lock let go of: what kept_blocks_ has no room for is
       unmapped, and the shootdown waits on every other CPU */
    for (ulong i = keep_shared_many(log, spill, spilled); i < spilled; i++)
    {
        if (!fixed_pg_alloc_[log].free(spill[i]))
            PANIC("Can't free kept block 0x%p", spill[i]);
    }
    return true;
}

bool PageAllocatorImpl::keep_shared(size_t log, Kept* block)
{
    return keep_shared_many(log, &block, 1) == 1;
}

ulong PageAllocatorImpl::keep_shared_many(size_t log, Kept* const* blocks, ulong count)
{
    /* Nothing to keep is no reason to take a lock every CPU shares: a free
       its own cache took called here with none, and on 48 CPUs every such
       free waited its turn at this lock (heapbench, Newton) */
    if (count == 0)
        return 0;

    auto& list = kept_blocks_[log];

    stdlib::AutoLock lock(list.lock);
    ulong kept = 0;
    for (; kept < count && list.count < list.limit; kept++)
    {
        Kept* block = blocks[kept];
        block->next = list.head;
        block->mark = KEPT_MARK;
        list.head = block;
        list.count++;
    }
    return kept;
}

ulong PageAllocatorImpl::take_shared_many(size_t log, Kept** blocks, ulong count)
{
    if (count == 0)
        return 0;

    auto& list = kept_blocks_[log];

    stdlib::AutoLock lock(list.lock);
    ulong taken = 0;
    for (; taken < count && list.head != nullptr; taken++)
    {
        Kept* block = list.head;
        list.head = block->next;
        list.count--;
        blocks[taken] = block;
    }
    return taken;
}

/* Every CPU's cache and kept_blocks_, each under its own lock -- never two at
   once. Only for a block that carries the mark, which a block handed out
   does not, so a free reaches here for a double free or a block whose
   owner happened to write the mark's very words. */
bool PageAllocatorImpl::is_kept(size_t log, Kept* block)
{
    if (log < CPU_KEPT_LOGS)
    {
        for (auto& cpu : cpu_kept_blocks_)
        {
            stdlib::AutoLock lock(cpu.lock);
            const CpuKeptSize& size = cpu.sizes[log];
            for (ulong i = 0; i < size.count; i++)
                if (size.blocks[i] == block)
                    return true;
        }
    }

    auto& list = kept_blocks_[log];
    stdlib::AutoLock lock(list.lock);
    for (Kept* kept = list.head; kept != nullptr; kept = kept->next)
        if (kept == block)
            return true;
    return false;
}

void* PageAllocatorImpl::take_kept(size_t log)
{
    BUG_ON(log >= stdlib::array_size(kept_blocks_));
    Kept* block = nullptr;

    CpuKept* cpu = this_cpu_kept(log);
    if (cpu != nullptr)
    {
        stdlib::AutoLock lock(cpu->lock);
        CpuKeptSize& size = cpu->sizes[log];
        /* Refilled to half, kept_blocks_' lock taken once for all of them --
           inside this CPU's, never the other way round: the other half is
           room for the frees to come. A cache of none takes one. */
        if (size.count == 0)
            size.count = take_shared_many(log, size.blocks, stdlib::max<ulong>(1, (size.limit + 1) / 2));
        if (size.count == 0)
            return nullptr;
        block = size.blocks[--size.count];
    }
    else if (take_shared_many(log, &block, 1) == 0)
        return nullptr;

    /* Every block a cache or kept_blocks_ holds was marked on its way in
       (keep, keep_shared), and nobody writes a kept block. One taken without
       the mark was taken before -- kept twice, and handed out twice -- or
       written by a holder that had freed it: either way a second owner of
       memory somebody still uses, stopped here rather than found later as
       its data gone wrong. */
    if (block->mark != KEPT_MARK)
        PANIC("take_kept: kept block 0x%p of %lu pages is not marked (0x%lX): kept twice, or written after its free",
            static_cast<void*>(block), 1UL << log, block->mark);
    /* The caller's now: unmarked, so that its free does not go looking */
    block->mark = 0;
    return block;
}

/* Each list is taken whole under its lock and released with the lock let
   go of: a release unmaps, and the shootdown waits on every other CPU */
bool PageAllocatorImpl::trim()
{
    bool trimmed = false;
    for (auto& cpu : cpu_kept_blocks_)
    {
        for (size_t log = 0; log < CPU_KEPT_LOGS; log++)
        {
            Kept* blocks[CPU_KEPT_MAX];
            ulong count;
            {
                stdlib::AutoLock lock(cpu.lock);
                CpuKeptSize& size = cpu.sizes[log];
                count = size.count;
                for (ulong i = 0; i < count; i++)
                    blocks[i] = size.blocks[i];
                size.count = 0;
            }

            for (ulong i = 0; i < count; i++)
            {
                if (!fixed_pg_alloc_[log].free(blocks[i]))
                    PANIC("Can't free kept block 0x%p", blocks[i]);
                trimmed = true;
            }
        }
    }

    for (size_t log = 0; log < stdlib::array_size(kept_blocks_); log++)
    {
        Kept* head;
        {
            stdlib::AutoLock lock(kept_blocks_[log].lock);
            head = kept_blocks_[log].head;
            kept_blocks_[log].head = nullptr;
            kept_blocks_[log].count = 0;
        }

        while (head != nullptr)
        {
            Kept* next = head->next;
            if (!fixed_pg_alloc_[log].free(head))
                PANIC("Can't free kept block 0x%p", head);
            head = next;
            trimmed = true;
        }
    }
    return trimmed;
}

void PageAllocatorImpl::set_kept_limits(ulong free_pages_count)
{
    ulong kept_pages = stdlib::min<ulong>(KEPT_PAGES_MAX, free_pages_count / KEPT_RAM_SHARE);
    for (size_t i = 0; i < stdlib::array_size(kept_blocks_); i++)
    {
        stdlib::AutoLock lock(kept_blocks_[i].lock);
        kept_blocks_[i].limit = kept_pages >> i;
    }

    /* A CPU keeps no more of a size than kept_blocks_ may: on a machine too
       small to keep any, none */
    for (auto& cpu : cpu_kept_blocks_)
    {
        stdlib::AutoLock lock(cpu.lock);
        for (size_t i = 0; i < CPU_KEPT_LOGS; i++)
        {
            ulong want = stdlib::min<ulong>(CPU_KEPT_MAX, stdlib::max<ulong>(1, CPU_KEPT_PAGES >> i));
            cpu.sizes[i].limit = stdlib::min<ulong>(want, kept_blocks_[i].limit);
        }
    }
}

void* PageAllocatorImpl::alloc_map_pages(size_t num_pages, ulong* phys_addr)
{
    BUG_ON(num_pages == 0);

    size_t log = stdlib::log2(num_pages);
    if (log >= DMA_PAGE_LOG_LIMIT)
        return nullptr;

    /* Kept blocks hold pages and this size's VA both: once more without
       them before refusing */
    void* result = try_alloc_map_pages(log, phys_addr);
    if (result == nullptr && trim())
        result = try_alloc_map_pages(log, phys_addr);
    return result;
}

void* PageAllocatorImpl::try_alloc_map_pages(size_t log, ulong* phys_addr)
{
    size_t rounded_pages = 1UL << log;
    auto& pt = PageTable::get_instance();
    Page* pages = pt.alloc_contiguous_pages(rounded_pages);
    if (!pages)
        return nullptr;

    void* result = dma_pg_alloc(log).map(pages);
    if (!result)
    {
        for (size_t i = 0; i < rounded_pages; i++)
            pt.free_page(&pages[i]);
        return nullptr;
    }
    *phys_addr = pages->get_phy_address();
    return result;
}

/* Not kept: a DMA buffer's pages go back to the page allocator as they
   always have */
void PageAllocatorImpl::unmap_free_pages(void* ptr)
{
    release(ptr);
}

void* PageAllocatorImpl::map_pages(size_t num_pages, ulong* phys_addrs)
{
    BUG_ON(num_pages == 0);

    size_t log = stdlib::log2(num_pages);
    if (log >= stdlib::array_size(fixed_pg_alloc_))
        return nullptr;

    return fixed_pg_alloc_[log].map_phys(phys_addrs, num_pages);
}

void PageAllocatorImpl::unmap_pages(void* ptr, size_t num_pages)
{
    BUG_ON(num_pages == 0);

    size_t log = stdlib::log2(num_pages);
    if (log >= stdlib::array_size(fixed_pg_alloc_))
    {
        PANIC("Can't unmap addr 0x%p num_pages %lu", ptr, num_pages);
        return;
    }

    if (!fixed_pg_alloc_[log].unmap(ptr, num_pages))
        PANIC("Can't unmap addr 0x%p num_pages %lu", ptr, num_pages);
}

void* PageAllocatorImpl::map_large_pages(size_t num_pages, ulong* phys_addrs)
{
    BUG_ON(num_pages == 0);

    if (num_pages > PageTable::MAX_LARGE_MAP_PAGES)
        return nullptr;

    return large_pg_alloc_.map_phys(phys_addrs, num_pages);
}

void PageAllocatorImpl::unmap_large_pages(void* ptr, size_t num_pages)
{
    BUG_ON(num_pages == 0 || num_pages > PageTable::MAX_LARGE_MAP_PAGES);

    if (!large_pg_alloc_.unmap(ptr, num_pages))
        PANIC("Can't unmap large run 0x%p num_pages %lu", ptr, num_pages);
}

}
}