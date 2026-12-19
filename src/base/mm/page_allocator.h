#pragma once

#include <include/const.h>
#include <kernel/spin_lock.h>
#include <lib/list_entry.h>

#include "block_allocator.h"
#include "cpu_cache.h"
#include "va_allocator.h"
#include "page_table.h"

namespace kernel
{

namespace mm
{

struct Page;

class PageAllocator
{
public:
    /* zero: whether the block must come back zeroed, as fresh pages are */
    virtual void* alloc(size_t num_pages, bool zero) = 0;
    virtual void free(void* ptr) = 0;
    virtual void* alloc_map_pages(size_t num_pages, ulong* phys_addr) = 0;
    virtual void unmap_free_pages(void* ptr) = 0;
    virtual void* map_pages(size_t num_pages, ulong* phys_addrs) = 0;
    virtual void unmap_pages(void* ptr, size_t num_pages) = 0;
    virtual bool trim() = 0;
};

class FixedPageAllocator
{
public:
    FixedPageAllocator();
    virtual ~FixedPageAllocator();

    static const size_t MAX_PAGE_COUNT = PageTable::MAX_CONTIGUOUS_PAGES;

    bool setup(ulong start, ulong end, ulong page_count);

    void* alloc();
    void* map(Page* pages);
    void* map_phys(ulong* phys_addrs, size_t count);
    bool free(void* addr);
    bool unmap(void* addr, size_t count);
    bool contains(void* addr);
    /* free in two halves, for heapcheck=on: the block unmapped and its
       pages given back, every CPU's translation of it gone -- and later, on
       its own, the address made free again */
    bool free_keeping_va(void* addr);
    void free_va(void* addr);

    /* How many blocks of this size there are addresses for */
    ulong block_count() const { return va_alloc_.block_count(); }

private:
    FixedPageAllocator(const FixedPageAllocator& other) = delete;
    FixedPageAllocator(FixedPageAllocator&& other) = delete;
    FixedPageAllocator& operator=(const FixedPageAllocator& other) = delete;
    FixedPageAllocator& operator=(FixedPageAllocator&& other) = delete;

    void unmap_and_free(ulong va);

    VaAllocator va_alloc_;
    ulong page_count_;
};

/* final, with a destructor that is not virtual: the per-CPU caches below are
   aligned to cache lines, which makes the class over-aligned, and a virtual
   destructor of an over-aligned class calls the aligned operator delete the
   kernel does not have. The one instance is a static nobody deletes. */
class PageAllocatorImpl final : public PageAllocator
{
public:
	static PageAllocatorImpl& get_instance()
	{
		static PageAllocatorImpl instance;
		return instance;
	}

    bool setup();

    virtual void* alloc(size_t num_pages, bool zero) override;
    virtual void free(void* pages) override;
    virtual void* alloc_map_pages(size_t num_pages, ulong* phys_addr) override;
    virtual void unmap_free_pages(void* ptr) override;
    virtual void* map_pages(size_t num_pages, ulong* phys_addrs) override;
    virtual void unmap_pages(void* ptr, size_t num_pages) override;

    /* What alloc of num_pages takes: a block of its size class, a power of
       two of pages, every one of them backed -- a run of five takes eight.
       0 for none, or for a count past the largest class, which alloc
       refuses. */
    static size_t footprint(size_t num_pages);

    /* map_pages for runs past the largest block: up to
       PageTable::MAX_LARGE_MAP_PAGES pages, from a window of blocks that big */
    void* map_large_pages(size_t num_pages, ulong* phys_addrs);
    void unmap_large_pages(void* ptr, size_t num_pages);

    /* Hand every block the caches below hold back to the page allocator;
       whether there was one. Called without a spin lock held: it unmaps,
       and an unmap shoots down every CPU's TLB. */
    virtual bool trim() override;

private:
    PageAllocatorImpl();
    ~PageAllocatorImpl();

    static const size_t PAGE_LOG_LIMIT = stdlib::const_log2(PageTable::MAX_CONTIGUOUS_PAGES) + 1;
    static const size_t DMA_PAGE_LOG_LIMIT = stdlib::const_log2(PageTable::MAX_DMA_CONTIGUOUS_PAGES) + 1;
    static const size_t LARGE_DMA_LOGS = DMA_PAGE_LOG_LIMIT - PAGE_LOG_LIMIT;

    static ulong class_bytes(ulong start, ulong free_pages, ulong frame_bytes);

    /* Free and Alloc keep a block of the heap's freed with its pages still
       mapped, and hand it out again: a block that comes back costs neither
       a map nor -- on x86, where each unmap is an IPI to every other CPU and
       a wait for all of them -- a shootdown. A kept block is threaded
       through its own first words, and marked, so that a second free of it
       is caught rather than handing it out twice. Each size has a bound, in
       pages, that RAM sets at Setup; Trim, and an allocation that finds no
       page, empty them. alloc_map_pages's runs are not kept: a DMA buffer goes
       back as it always has. */
    struct Kept
    {
        Kept* next;
        ulong mark;
    };

    struct KeptList
    {
        SpinLock lock;
        Kept* head = nullptr;
        ulong count = 0;
        /* Blocks, not pages; 0 until Setup, which keeps nothing */
        ulong limit = 0;
    };

    static constexpr ulong KEPT_MARK = 0x4B4550544B455054UL;

    /* The most pages each size keeps: a two-thousandth of the pages free at
       Setup, and never more than 32 MiB. A machine of 1 GiB keeps what it
       always did, 512 KiB a size; one of 64 GiB or more the 32 MiB. The
       list is what the CPUs' caches trade through, and where a block the
       list has no room for goes, it is unmapped and every CPU's TLB shot
       down: 512 KiB was eight blocks of 64 KiB for Newton's 48 CPUs. */
    static constexpr ulong KEPT_PAGES_MAX = 8192;
    static constexpr ulong KEPT_RAM_SHARE = 2048;

    /* In front of kept_blocks_, for every size, a few kept blocks a CPU,
       under a lock only that CPU takes (and Trim), as AllocatorImpl's
       caches are in front of its pools: CPUs allocating a size took
       kept_blocks_' lock in turn -- a pair of 4 KiB blocks cost ten times
       on four CPUs what it did on one, and one of 64 KiB two thousand times
       on 48 (heapbench). A free a full cache cannot take spills the older
       half of it to kept_blocks_, under its lock once; an allocation an
       empty one cannot serve refills it to half from there, the same. A
       block in a CPU's cache is kept as one in kept_blocks_ is: mapped,
       marked, nobody's. */
    static constexpr size_t CPU_KEPT_LOGS = PAGE_LOG_LIMIT;
    /* Pages a CPU keeps of each size: sixteen blocks of a page, eight of
       two, four of four, two of eight, one of each larger size -- at most
       1.2 MiB a CPU -- and none past kept_blocks_' own bound */
    static constexpr ulong CPU_KEPT_PAGES = 16;
    /* The most blocks of one size a CPU keeps: the page's sixteen */
    static constexpr ulong CPU_KEPT_MAX = CPU_KEPT_PAGES;

    struct CpuKeptSize
    {
        ulong count = 0;
        /* 0 until Setup, which keeps nothing */
        ulong limit = 0;
        Kept* blocks[CPU_KEPT_MAX];
    };

    struct alignas(64) CpuKept
    {
        SpinLock lock;
        CpuKeptSize sizes[CPU_KEPT_LOGS];
    };

    /* This CPU's cache of kept blocks, for a size it has one of; nullptr
       otherwise */
    CpuKept* this_cpu_kept(size_t log);

    /* A freed block onto this CPU's cache, or kept_blocks_; false if neither
       took it */
    bool keep(size_t log, void* ptr);
    /* A block onto kept_blocks_; false if it is full */
    bool keep_shared(size_t log, Kept* block);
    /* Blocks onto kept_blocks_, under its lock once: how many of them, from
       the first, it had room for */
    ulong keep_shared_many(size_t log, Kept* const* blocks, ulong count);
    /* Up to count blocks off kept_blocks_ into blocks, under its lock once:
       how many there were */
    ulong take_shared_many(size_t log, Kept** blocks, ulong count);
    /* The bounds of every list and cache, from the pages free at Setup */
    void set_kept_limits(ulong free_pages_count);
    /* Whether a block is kept, in any CPU's cache or kept_blocks_: the
       double-free check, for a block that carries the mark */
    bool is_kept(size_t log, Kept* block);
    /* A kept block, its mark cleared, from this CPU's cache or kept_blocks_;
       nullptr if there is none */
    void* take_kept(size_t log);
    /* Which of fixed_pg_alloc_ holds addr; false if none does */
    bool class_of(void* addr, size_t& log);
    /* Unmap and free a block: what Free did before blocks were kept */
    void release(void* addr);
    /* One try at alloc_map_pages, of 1 << log pages */
    void* try_alloc_map_pages(size_t log, ulong* phys_addr);
    /* The allocator of a DMA size: the general heap's for the small ones,
       the large-DMA pools above them. */
    FixedPageAllocator& dma_pg_alloc(size_t log);

    PageAllocatorImpl(const PageAllocatorImpl& other) = delete;
    PageAllocatorImpl(PageAllocatorImpl&& other) = delete;
    PageAllocatorImpl& operator=(const PageAllocatorImpl& other) = delete;
    PageAllocatorImpl& operator=(PageAllocatorImpl&& other) = delete;

    FixedPageAllocator fixed_pg_alloc_[PAGE_LOG_LIMIT];
    FixedPageAllocator large_dma_pg_alloc_[LARGE_DMA_LOGS];

    /* How many large runs can be mapped at once -- one less, the first
       block holding the window's own bitmap. 1 GiB of VA, which costs page
       tables only where a run is mapped. */
    static const size_t LARGE_BLOCK_COUNT = 64;
    FixedPageAllocator large_pg_alloc_;

    KeptList kept_blocks_[PAGE_LOG_LIMIT];
    CpuKept cpu_kept_blocks_[CACHE_CPUS]; /* cpu_cache.h's */

public:
    /* heapcheck=on: the frees of a size whose addresses are held back from
       the allocations after them -- a freed address handed out again only
       once this many more of its size have been freed. Or fewer: no more
       than half of a size's addresses are held back at once. A size of
       large blocks has a few hundred addresses, and with this many of them
       held it had none left to give: the heap out of memory with the
       memory free. */
    static constexpr ulong QUARANTINE = 1024;

private:
    struct Quarantine
    {
        SpinLock lock;
        ulong held[QUARANTINE] = {};
        ulong next = 0;
        ulong count = 0;
        /* How many of held are used: QUARANTINE, or half the size's
           addresses where that is fewer -- 0 for a size of one */
        ulong limit = 0;
    };

    /* heapcheck=on (Parameters::is_heap_check), read at setup: Free unmaps
       a block and gives its pages back at once, keeping nothing, and its
       address joins its size's quarantine -- a stale read or write through
       it a page fault, not somebody else's data */
    bool heap_check_ = false;
    Quarantine quarantine_[PAGE_LOG_LIMIT];
    void release_quarantined(size_t log, void* addr);
};

}
}