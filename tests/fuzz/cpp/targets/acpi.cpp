// The ACPI tables (drivers/acpi.cpp): what an x86 machine's firmware -- or a
// cloud's hypervisor -- says the machine is: its CPUs, its interrupt
// controllers and how the legacy IRQs reach them, the HPET, the reset
// register, a watchdog of the firmware's own. All of it is read once, at
// boot, through the tmp_map window, before a headless machine has a console,
// and a failure there is a boot that stops. Physical memory is the input's
// -- sparse, zeros where nothing was put -- with an RSDP in the Multiboot
// tag's copy, the EBDA or the BIOS area among decoys, an RSDT or an XSDT,
// and tables below and above 4 GiB, across page ends, over each other: a
// MADT of every entry kind, a FADT, an HPET table and a WDAT of every
// length, a DMAR of units, reserved regions and device scopes cut and
// overlong and of more than is kept (and Hertz's, as its firmware wrote
// it), an MCFG of windows of every segment, alignment and reach, the SSDTs
// and the rest a firmware lists, and seconds of the kinds
// read among them; the DSDT the FADT names by either of its fields or by
// neither -- pages of AML nobody runs, with a \_S5 in it as a firmware
// writes one and as none does, across a page's end, cut by the table's, in
// a table as long as one may be or longer; now and then damaged anywhere.
// The window is emulated to
// the slot: a mapping is a copy of the pages it maps between poisoned ones,
// each page is let go of by itself, and the window refuses a mapping where
// the input says. The machine is held to a reader of it written from
// acpi.h -- the RSDP the search finds, the root, the first table of each
// kind that can be mapped, the CPUs, the IO-APIC the driver can drive, the
// overrides, the FADT's, HPET's and WDAT's fields, the sleep types of the
// DSDT's \_S5, and whether it boots at all -- and any machine, the window
// cut short or not, to this: nothing read
// past a mapping, nothing mapped past the physical address space or longer
// than a table can be, no more of the window held at once than acpi.h
// bounds, and nothing held once the parse is done but the local APIC's and
// the IO-APIC's pages -- and not those if it failed.
#include "host.h"

#define private public
#include <drivers/acpi.h>
#include <arch/x86_64/apic_map.h>
#include <arch/x86_64/lapic.h>
#include <kernel/numa.h>
#include <kernel/cpu.h>
#include <mm/page_table.h>
#undef private

#include <arch/x86_64/grub.h>
#include <mm/memory_map.h>

#include "fuzz.h"
#include "kernel.h"

#include <sanitizer/asan_interface.h>

using namespace kernel;
using kernel::mm::PageTable;

namespace
{

typedef unsigned long long ull;

const u64 PAGE_BYTES = consts::PAGE_SIZE;
const u64 MAX_PHYS = mm::MemoryMap::MAX_PHYS_ADDR;
const u64 MAX_TABLE_LENGTH = Acpi::MAX_TABLE_LENGTH;
const u64 MAX_DSDT_LENGTH = Acpi::MAX_DSDT_LENGTH;
const size_t WINDOW_SLOTS = PageTable::TMP_MAP_SHARED_COUNT;

/* What of the window the parse may hold at once (acpi.h): the root and a
   table of each kind, each at most MAX_TABLE_LENGTH long and so across at
   most that many pages and one more; then a header looked at, across two,
   or the local APIC's page and two IO-APICs', the one kept and the one
   taking its place. The DSDT is read once those are let go of, and holds
   less: the APICs' two pages, and its header or a page of it with the start
   of the next, across two. */
const size_t MAX_TABLE_PAGES = Acpi::MAX_TABLE_LENGTH / consts::PAGE_SIZE + 1;
const size_t MAX_HELD = (Acpi::MAX_TABLES + 1) * MAX_TABLE_PAGES + 3;

/* ---- physical memory: sparse, zeros where nothing was put ---- */

std::map<u64, std::vector<uint8_t>> phys;

void poke(u64 addr, const uint8_t* bytes, size_t len)
{
    while (len != 0)
    {
        u64 page = addr & ~(PAGE_BYTES - 1);
        size_t at = addr - page;
        size_t chunk = std::min<size_t>(len, PAGE_BYTES - at);
        auto& p = phys[page];
        if (p.empty())
            p.assign(PAGE_BYTES, 0);
        memcpy(p.data() + at, bytes, chunk);
        addr += chunk;
        bytes += chunk;
        len -= chunk;
    }
}

void poke(u64 addr, const std::vector<uint8_t>& bytes)
{
    poke(addr, bytes.data(), bytes.size());
}

uint8_t peek(u64 addr)
{
    auto it = phys.find(addr & ~(PAGE_BYTES - 1));
    return (it == phys.end()) ? 0 : it->second[addr & (PAGE_BYTES - 1)];
}

/* A little-endian word of physical memory */
u64 read(u64 addr, int bytes)
{
    u64 x = 0;
    for (int i = bytes - 1; i >= 0; i--)
        x = (x << 8) | peek(addr + i);
    return x;
}

bool is(u64 addr, const char* signature)
{
    for (size_t i = 0; i < strlen(signature); i++)
    {
        if (peek(addr + i) != static_cast<uint8_t>(signature[i]))
            return false;
    }
    return true;
}

/* ---- the tmp_map window ---- */

struct Mapping
{
    u64 phys_page;
    size_t pages;
    uint8_t* block;
    std::vector<bool> held;
};

/* By the VA of the first page mapped */
std::map<ulong, Mapping> maps;
size_t held;
/* The slots the window has for the parse, and the mapping it refuses (-1:
   none): the input's */
size_t window = WINDOW_SLOTS;
long fail_at = -1;
long map_calls;
bool refused;

void release(std::map<ulong, Mapping>::iterator it)
{
    ASAN_UNPOISON_MEMORY_REGION(it->second.block, (it->second.pages + 2) * PAGE_BYTES);
    free(it->second.block);
    maps.erase(it);
}

/* The mapping a VA is in, and which of its pages */
bool find(ulong va, std::map<ulong, Mapping>::iterator& it, size_t& page)
{
    it = maps.upper_bound(va);
    if (it == maps.begin())
        return false;
    --it;
    if (va >= it->first + it->second.pages * PAGE_BYTES)
        return false;
    page = (va - it->first) / PAGE_BYTES;
    return true;
}

/* The physical address a VA of the window maps, held */
u64 phys_of(const void* va)
{
    std::map<ulong, Mapping>::iterator it;
    size_t page = 0;
    ulong v = reinterpret_cast<ulong>(va);
    INVARIANT(find(v, it, page) && it->second.held[page], "0x%lx is no page of the window held", v);
    return it->second.phys_page + page * PAGE_BYTES + (v & (PAGE_BYTES - 1));
}

/* tmp_map_page, tmp_map_address and tmp_map_range: len bytes at phys, in the
   window as the kernel's are, one slot a page. The pages are whole for the
   first two, whose callers read a page -- the RSDP's search, the BIOS data
   area -- or hand it to a driver, and for tmp_map_range only the range: what
   ACPI maps that way is a table, and all a parser may read of it. */
ulong map(u64 pa, u64 len, bool exact)
{
    INVARIANT(len <= MAX_TABLE_LENGTH && pa <= MAX_PHYS && len <= MAX_PHYS - pa,
        "a mapping of 0x%llx bytes at 0x%llx: longer than a table, or past the physical address space",
        (ull)len, (ull)pa);
    u64 offset = pa & (PAGE_BYTES - 1);
    size_t pages = (offset + len + PAGE_BYTES - 1) / PAGE_BYTES;
    if (pages == 0)
        pages = 1;
    if (map_calls++ == fail_at || held + pages > window)
    {
        refused = true;
        return 0;
    }

    void* block = nullptr;
    INVARIANT(posix_memalign(&block, PAGE_BYTES, (pages + 2) * PAGE_BYTES) == 0, "no host memory");
    uint8_t* b = static_cast<uint8_t*>(block);
    u64 phys_page = pa - offset;
    for (size_t p = 0; p < pages; p++)
    {
        auto it = phys.find(phys_page + p * PAGE_BYTES);
        if (it == phys.end())
            memset(b + (p + 1) * PAGE_BYTES, 0, PAGE_BYTES);
        else
            memcpy(b + (p + 1) * PAGE_BYTES, it->second.data(), PAGE_BYTES);
    }
    ASAN_POISON_MEMORY_REGION(b, PAGE_BYTES);
    ASAN_POISON_MEMORY_REGION(b + (pages + 1) * PAGE_BYTES, PAGE_BYTES);
    if (exact)
    {
        ASAN_POISON_MEMORY_REGION(b + PAGE_BYTES, offset);
        ASAN_POISON_MEMORY_REGION(b + PAGE_BYTES + offset + len, pages * PAGE_BYTES - offset - len);
    }
    ulong va = reinterpret_cast<ulong>(b + PAGE_BYTES);
    maps[va] = {phys_page, pages, b, std::vector<bool>(pages, true)};
    held += pages;
    INVARIANT(held <= MAX_HELD, "the parse holds %zu slots of the window at once, past the %zu acpi.h bounds",
        held, MAX_HELD);
    return va + offset;
}

}

namespace kernel
{
namespace mm
{

PageTable::PageTable()
{
}

PageTable::~PageTable()
{
}

ulong PageTable::tmp_map_page(ulong phy_addr)
{
    INVARIANT((phy_addr & (PAGE_BYTES - 1)) == 0, "tmp_map_page(0x%lx), not a page", phy_addr);
    return map(phy_addr, 1, false);
}

ulong PageTable::tmp_map_address(ulong phy_addr)
{
    return map(phy_addr, 1, false);
}

ulong PageTable::tmp_map_range(ulong phy_addr, size_t len)
{
    return map(phy_addr, len, true);
}

ulong PageTable::tmp_unmap_page(ulong virt_addr)
{
    std::map<ulong, Mapping>::iterator it;
    size_t page = 0;
    INVARIANT((virt_addr & (PAGE_BYTES - 1)) == 0 && find(virt_addr, it, page) && it->second.held[page],
        "tmp_unmap_page(0x%lx), which is no slot held", virt_addr);
    it->second.held[page] = false;
    held--;
    u64 pa = it->second.phys_page + page * PAGE_BYTES;
    ASAN_POISON_MEMORY_REGION(reinterpret_cast<void*>(virt_addr), PAGE_BYTES);
    if (std::find(it->second.held.begin(), it->second.held.end(), true) == it->second.held.end())
        release(it);
    return pa;
}

}

/* The CPUs the MADT names, as the CPU table takes them */
std::vector<ulong> inserted;

u32 Lapic::get_apic_id()
{
    return 0;
}

bool CpuTable::insert_cpu(ulong index)
{
    if (index >= MAX_CPUS || std::find(inserted.begin(), inserted.end(), index) != inserted.end())
        return false;
    inserted.push_back(index);
    return true;
}

namespace grub
{

/* What the Multiboot ACPI tag carried, if the input gives one */
std::vector<uint8_t> rsdp;

const void* get_acpi_rsdp(size_t& size)
{
    size = rsdp.size();
    return size ? rsdp.data() : nullptr;
}

}
}

namespace
{

/* ---- the machine ---- */

void put(std::vector<uint8_t>& v, size_t at, u64 x, int bytes)
{
    if (v.size() < at + bytes)
        v.resize(at + bytes, 0);
    for (int i = 0; i < bytes; i++)
        v[at + i] = static_cast<uint8_t>(x >> (8 * i));
}

/* An SDT: its header, then body */
std::vector<uint8_t> sdt(const char* signature, const std::vector<uint8_t>& body)
{
    std::vector<uint8_t> t(sizeof(Acpi::ACPISDTHeader), 0);
    memcpy(t.data(), signature, 4);
    put(t, 4, t.size() + body.size(), 4);
    t[8] = 1;
    memcpy(t.data() + 10, "NOSFUZ", 6);
    t.insert(t.end(), body.begin(), body.end());
    return t;
}

void checksum(std::vector<uint8_t>& v, size_t len, size_t at)
{
    uint8_t sum = 0;
    v[at] = 0;
    for (size_t i = 0; i < len; i++)
        sum = static_cast<uint8_t>(sum + v[i]);
    v[at] = static_cast<uint8_t>(-sum);
}

std::vector<uint8_t> make_rsdp(uint8_t revision, u32 rsdt, u64 xsdt)
{
    std::vector<uint8_t> r(revision >= 2 ? 36 : 20, 0);
    memcpy(r.data(), "RSD PTR ", 8);
    memcpy(r.data() + 9, "NOSFUZ", 6);
    r[15] = revision;
    put(r, 16, rsdt, 4);
    if (revision >= 2)
    {
        put(r, 20, 36, 4);
        put(r, 24, xsdt, 8);
    }
    checksum(r, 20, 8);
    if (revision >= 2)
        checksum(r, 36, 32);
    return r;
}

void shuffle(fuzz::Input& in, std::vector<std::vector<uint8_t>>& v)
{
    for (size_t i = v.size(); i > 1; i--)
        std::swap(v[i - 1], v[in.below(i)]);
}

std::vector<uint8_t> madt_body(fuzz::Input& in)
{
    std::vector<std::vector<uint8_t>> entries;

    /* The CPUs, some disabled, now and then with ids past MAX_CPUS or twice */
    const bool x2 = in.boolean();
    size_t cpus = x2 && in.chance(16) ? 256 : (in.chance(16) ? in.below(100) : in.range(1, 16));
    for (size_t i = 0; i < cpus; i++)
    {
        bool wide = in.chance(8) ? !x2 : x2;
        uint32_t id = in.chance(16) ? in.value32() : static_cast<uint32_t>(i);
        std::vector<uint8_t> e;
        if (wide)
        {
            e = {9, 16, 0, 0};
            put(e, 4, id, 4);
            put(e, 12, i, 4);
        }
        else
            e = {0, 8, static_cast<uint8_t>(i), static_cast<uint8_t>(id)};
        put(e, wide ? 8 : 4, in.chance(24) ? in.u32() & ~1u : 1, 4);
        entries.push_back(e);
    }

    /* The IO-APICs: one, or AMD's two, the one at GSI 0 first -- or not,
       or none, or one whose registers run across its page's end */
    size_t io_apics = in.chance(16) ? in.below(5) : in.range(1, 2);
    const bool reversed = in.chance(48);
    for (size_t i = 0; i < io_apics; i++)
    {
        u32 addr = 0xFEC00000 + 0x1000 * static_cast<u32>(i);
        if (in.chance(16))
            addr += static_cast<u32>(in.boolean() ? in.below(0x1000) : 0xFC0 + in.below(0x40));
        u32 base = 24 * static_cast<u32>(reversed ? io_apics - 1 - i : i);
        if (in.chance(32))
            base = in.chance(128) ? 0 : in.value32();
        std::vector<uint8_t> e = {1, 12, static_cast<uint8_t>(cpus + i), 0};
        put(e, 4, addr, 4);
        put(e, 8, base, 4);
        entries.push_back(e);
    }

    /* The overrides a PC has -- the PIT on pin 2, the SCI level and low --
       and others: IRQs twice, GSIs past what the interrupt layer takes */
    if (!in.chance(32))
        entries.push_back({2, 10, 0, 0, 2, 0, 0, 0, 0, 0});
    if (!in.chance(32))
        entries.push_back({2, 10, 0, 9, 9, 0, 0, 0, 0xD, 0});
    for (size_t n = in.chance(16) ? in.below(80) : in.below(3); n > 0; n--)
    {
        std::vector<uint8_t> e = {2, 10, 0, static_cast<uint8_t>(in.chance(32) ? in.u8() : in.below(24))};
        put(e, 4, in.chance(32) ? in.value32() : in.below(64), 4);
        put(e, 8, in.u16(), 2);
        entries.push_back(e);
    }

    /* What this kernel does not read: NMIs, the local APIC's 64-bit
       address, and kinds past those */
    static const uint8_t OTHERS[][2] = {{4, 6}, {5, 12}, {10, 12}, {11, 80}, {13, 16}, {0x7F, 2}};
    for (size_t n = in.below(4); n > 0; n--)
    {
        const auto& o = OTHERS[in.below(sizeof(OTHERS) / sizeof(OTHERS[0]))];
        std::vector<uint8_t> e = fuzz::noise(in.u32(), o[1]);
        e[0] = o[0];
        e[1] = o[1];
        entries.push_back(e);
    }

    if (in.chance(32))
    {
        shuffle(in, entries);
        fuzz::reached("a MADT in any order");
    }

    /* An entry's length that is not its kind's: short of it, 0, past it */
    if (!entries.empty() && in.chance(16))
    {
        auto& e = entries[in.below(entries.size())];
        e[1] = static_cast<uint8_t>(in.boolean() ? in.below(e.size()) : e.size() + in.range(1, 16));
        fuzz::reached("a MADT entry of the wrong length");
    }

    std::vector<uint8_t> body;
    u32 lapic = 0xFEE00000;
    if (in.chance(16))
        lapic = in.boolean() ? in.u32() : lapic + static_cast<u32>(in.range(1, 0xFFF));
    put(body, 0, lapic, 4);
    put(body, 4, 1, 4);
    for (auto& e : entries)
        body.insert(body.end(), e.begin(), e.end());
    if (in.chance(16))
        body.resize(in.below(body.size() + 1));
    return body;
}

std::vector<uint8_t> fadt_body(fuzz::Input& in, u64 dsdt_at)
{
    /* ACPI 1.0's, 2.0's, 5.0's and 6's, less the header; and each side of
       where a field the kernel reads ends */
    static const size_t LENGTHS[] = {80, 208, 232, 240, 80, 208, 232, 240, 31, 32, 72, 73, 92, 93};
    size_t len = in.chance(32) ? in.below(300) : in.pick(LENGTHS);
    std::vector<uint8_t> body = fuzz::noise(in.u32(), len);
    if (len >= 32 && !in.chance(64))
        put(body, 28, 0x604, 4);
    if (len > 80 && !in.chance(64))
    {
        /* RESET_REG_SUP, and the reset register in I/O space: 0xCF9, the
           value 6 -- as much of it as the table holds */
        body[77] = static_cast<uint8_t>(body[77] | 0x04);
        body[80] = 1;
        for (size_t i = 0; i < 8 && 84 + i < len; i++)
            body[84 + i] = static_cast<uint8_t>(0xCF9ULL >> (8 * i));
        if (len > 92)
            body[92] = 6;
    }
    if (len >= 73 && in.boolean())
        body[72] = 0x32;

    /* PM1b: none, as on most machines, or one */
    if (len >= 36 && !in.chance(32))
        put(body, 32, 0, 4);

    /* The DSDT: by the 32-bit field and, where the table has it, by X_DSDT
       -- which is the one taken when it is not zero -- and at times by
       neither, or with one of them naming something else */
    if (len >= 8)
        put(body, 4, in.chance(24) ? (in.boolean() ? 0 : in.u32()) : static_cast<u32>(dsdt_at), 4);
    if (len >= 112)
        put(body, 104, in.chance(64) ? 0 : in.chance(16) ? in.u64() >> in.below(64) : dsdt_at, 8);
    return body;
}

/* A \_S5 as a firmware writes it -- NameOp, the name, a package of four
   constants, the first two the sleep types -- and as none does: at the root
   by its character, a PkgLength of more bytes than it takes or not the
   package's, a count that is not the elements', fewer elements than two, a
   sleep type past three bits or written as a word */
std::vector<uint8_t> s5_name(fuzz::Input& in)
{
    /* Now and then the longest one this kernel reads: the root's character,
       a PkgLength of four bytes, each sleep type behind its prefix -- what
       its look past a page's end is measured by */
    const bool longest = in.chance(32);

    std::vector<uint8_t> elements;
    const size_t count = in.chance(24) ? in.below(6) : 4;
    for (size_t i = 0; i < count; i++)
    {
        const uint8_t v = static_cast<uint8_t>((i >= 2) ? 0 : in.chance(16) ? in.u8() : in.below(8));
        if (longest && i < 2)
        {
            elements.push_back(0x0A);
            elements.push_back(v);
        }
        else if (in.chance(8))
        {
            const uint8_t word[] = {0x0B, v, 0};
            elements.insert(elements.end(), word, word + sizeof(word));
        }
        else if (v <= 1 && !in.chance(32))
        {
            elements.push_back(v);
        }
        else
        {
            elements.push_back(0x0A);
            elements.push_back(v);
        }
    }

    std::vector<uint8_t> n = {0x08};
    if (longest || in.chance(64))
        n.push_back(0x5C);
    const uint8_t name[] = {'_', 'S', '5', '_', 0x12};
    n.insert(n.end(), name, name + sizeof(name));

    const size_t follow = longest ? 3 : in.chance(32) ? in.range(1, 3) : 0;
    size_t len = 1 + follow + 1 + elements.size();
    if (in.chance(16))
        len = in.below(len + 4);
    if (follow == 0)
    {
        n.push_back(static_cast<uint8_t>(len & 0x3F));
    }
    else
    {
        n.push_back(static_cast<uint8_t>((follow << 6) | (len & 0x0F)));
        for (size_t i = 0; i < follow; i++)
            n.push_back(static_cast<uint8_t>(len >> (4 + 8 * i)));
    }
    /* The count of elements: now and then not theirs -- fewer than the two
       read, as often as anything */
    n.push_back(static_cast<uint8_t>(in.chance(16) ? (in.boolean() ? in.below(3) : in.u8()) : count));
    n.insert(n.end(), elements.begin(), elements.end());
    return n;
}

std::vector<uint8_t> hpet_body(fuzz::Input& in)
{
    size_t len = in.chance(32) ? in.below(24) : in.chance(32) ? 19 : 20;
    std::vector<uint8_t> body = fuzz::noise(in.u32(), len);
    if (len >= 16 && !in.chance(48))
    {
        body[4] = 0;
        put(body, 8, 0xFED00000, 8);
    }
    return body;
}

std::vector<uint8_t> wdat_body(fuzz::Input& in)
{
    std::vector<uint8_t> body = fuzz::noise(in.u32(), 32);
    size_t entries = in.below(8);
    put(body, 28, in.chance(32) ? in.u32() : entries, 4);
    for (size_t i = 0; i < entries; i++)
    {
        std::vector<uint8_t> entry = fuzz::noise(in.u32(), 24);
        if (in.chance(32))
        {
            /* An instruction on the RTC's ports */
            entry[4] = 1;
            put(entry, 8, 0x70, 8);
        }
        body.insert(body.end(), entry.begin(), entry.end());
    }
    if (in.chance(32))
        body.resize(in.chance(128) ? in.below(body.size() + 1) : body.size() - in.range(1, std::min<size_t>(body.size(), 24)));
    return body;
}

/* Hertz's DMAR (an MSI PRO B760M-P, an i3-14100) and MCFG past their
   headers, as its firmware wrote them: the graphics unit with its one
   endpoint, the unit of every other device with the IO-APIC's and the
   HPET's scopes, the graphics' reserved region; ECAM at 0xC0000000 for
   buses 0-255 */
const uint8_t HERTZ_DMAR[] = {
    0x26, 0x05, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x18, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xd9, 0xfe, 0x00, 0x00, 0x00, 0x00,
    0x01, 0x08, 0x00, 0x00, 0x00, 0x00, 0x02, 0x00,
    0x00, 0x00, 0x20, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x10, 0xd9, 0xfe, 0x00, 0x00, 0x00, 0x00,
    0x03, 0x08, 0x00, 0x00, 0x02, 0x00, 0x1e, 0x07,
    0x04, 0x08, 0x00, 0x00, 0x00, 0x00, 0x1e, 0x06,
    0x01, 0x00, 0x20, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x7c, 0x00, 0x00, 0x00, 0x00,
    0xff, 0xff, 0x7f, 0x80, 0x00, 0x00, 0x00, 0x00,
    0x01, 0x08, 0x00, 0x00, 0x00, 0x00, 0x02, 0x00,
};
const uint8_t HERTZ_MCFG[] = {
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0xc0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xff, 0x00, 0x00, 0x00, 0x00,
};

/* A device scope: an endpoint or a bridge by its path, an IO-APIC or an
   HPET by its id -- now and then of a kind past those, of no hops, of more
   hops than are kept, or of a length that is not its path's */
std::vector<uint8_t> dmar_scope(fuzz::Input& in)
{
    static const uint8_t TYPES[] = {1, 1, 1, 2, 3, 4, 5, 0, 6, 0xFF};
    const size_t hops = in.chance(16) ? in.below(7) : in.range(1, 2);
    std::vector<uint8_t> d(6 + 2 * hops, 0);
    d[0] = in.pick(TYPES);
    d[1] = static_cast<uint8_t>(d.size());
    d[2] = in.chance(16) ? in.u8() : 0;
    d[4] = in.chance(16) ? in.u8() : static_cast<uint8_t>(in.below(4));
    d[5] = in.chance(8) ? in.u8() : 0;
    for (size_t h = 0; h < hops; h++)
    {
        d[6 + 2 * h] = static_cast<uint8_t>(in.chance(16) ? in.u8() : in.below(32));
        d[7 + 2 * h] = static_cast<uint8_t>(in.chance(16) ? in.u8() : in.below(8));
    }
    if (in.chance(32))
    {
        d[1] = in.boolean() ? static_cast<uint8_t>(in.below(d.size())) : static_cast<uint8_t>(d.size() + in.range(1, 9));
        fuzz::reached("a DMAR scope of the wrong length");
    }
    return d;
}

/* A DMAR: units -- the last of them mostly of every device -- reserved
   regions, and what this kernel does not read (ATSRs, RHSAs, SATCs, kinds
   past those); each now and then of the wrong length, of more scopes than
   are kept, the whole cut short; or Hertz's, at times damaged */
std::vector<uint8_t> dmar_body(fuzz::Input& in)
{
    if (in.chance(8))
    {
        std::vector<uint8_t> body(HERTZ_DMAR, HERTZ_DMAR + sizeof(HERTZ_DMAR));
        if (in.chance(8))
            body[in.below(body.size())] ^= static_cast<uint8_t>(in.range(1, 255));
        fuzz::reached("Hertz's DMAR");
        return body;
    }

    static const uint8_t WIDTHS[] = {38, 38, 45, 47, 51, 62, 63, 0xFF};
    std::vector<uint8_t> body(12, 0);
    body[0] = in.chance(16) ? in.u8() : in.pick(WIDTHS);
    body[1] = static_cast<uint8_t>(in.below(8));

    const size_t count = in.chance(16) ? in.below(24) : in.range(1, 4);
    for (size_t i = 0; i < count; i++)
    {
        const size_t kind = in.below(10);
        std::vector<uint8_t> s;
        if (kind <= 5)
        {
            s.assign(16, 0);
            put(s, 0, 0, 2);
            s[4] = (i + 1 == count) ? static_cast<uint8_t>(in.chance(8) ? 0 : 1) : static_cast<uint8_t>(in.chance(8));
            s[5] = in.chance(16) ? in.u8() : 0;
            put(s, 6, in.chance(16) ? in.u16() : 0, 2);
            put(s, 8, in.chance(16) ? in.u64() : 0xFED90000ULL + 0x1000 * i, 8);
        }
        else if (kind <= 7)
        {
            s.assign(24, 0);
            put(s, 0, 1, 2);
            put(s, 6, in.chance(16) ? in.u16() : 0, 2);
            const u64 base = in.chance(16) ? in.u64() : 0x7C000000ULL + (in.below(64) << 20);
            put(s, 8, base, 8);
            put(s, 16, in.chance(16) ? in.u64() : base + (in.range(1, 64) << 20) - 1, 8);
        }
        else
        {
            static const uint16_t OTHER_KINDS[] = {2, 3, 4, 5, 6, 0x7F, 0xFFFF};
            s = fuzz::noise(in.u32(), 4 + in.below(40));
            put(s, 0, in.pick(OTHER_KINDS), 2);
        }
        if (kind <= 7)
        {
            const size_t scopes = in.chance(16) ? in.below(20) : in.below(4);
            for (size_t n = 0; n < scopes; n++)
            {
                std::vector<uint8_t> d = dmar_scope(in);
                s.insert(s.end(), d.begin(), d.end());
            }
        }
        put(s, 2, s.size(), 2);
        if (in.chance(32))
        {
            put(s, 2, in.boolean() ? in.below(s.size()) : s.size() + in.range(1, 64), 2);
            fuzz::reached("a DMAR structure of the wrong length");
        }
        body.insert(body.end(), s.begin(), s.end());
    }
    if (in.chance(32))
        body.resize(in.below(body.size() + 1));
    return body;
}

/* The SRAT's CPU entry: its local APIC id's (16 bytes) or its x2APIC id's
   (24), its domain's low byte where a revision 2 table has the other three
   after the SAPIC EID */
std::vector<uint8_t> srat_cpu(u32 domain, u32 apic, bool x2apic, bool enabled)
{
    std::vector<uint8_t> e(x2apic ? 24 : 16, 0);
    e[0] = x2apic ? 2 : 0;
    e[1] = static_cast<uint8_t>(e.size());
    if (x2apic)
    {
        put(e, 4, domain, 4);
        put(e, 8, apic, 4);
        put(e, 12, enabled ? 1 : 0, 4);
    }
    else
    {
        e[2] = static_cast<uint8_t>(domain);
        e[3] = static_cast<uint8_t>(apic);
        put(e, 4, enabled ? 1 : 0, 4);
        put(e, 9, domain >> 8, 3);
    }
    return e;
}

std::vector<uint8_t> srat_memory(u32 domain, u64 base, u64 len, u32 flags)
{
    std::vector<uint8_t> e(40, 0);
    e[0] = 1;
    e[1] = 40;
    put(e, 2, domain, 4);
    put(e, 8, base, 8);
    put(e, 16, len, 8);
    put(e, 28, flags, 4);
    return e;
}

/* The Supermicro X10DRi's SRAT (two E5-2670 v3, 256 GiB), as its firmware
   lays it out: 192 local APIC entries, 48 of them enabled -- each socket's
   cores, then their siblings -- and the rest a domain of 2 and an id of 0xFF;
   33 memory entries, 3 of them enabled; revision 3. Its SLIT is 10 and 21. */
std::vector<uint8_t> newton_srat()
{
    std::vector<uint8_t> body(12, 0);
    body[0] = 1;
    for (u32 sibling = 0; sibling < 2; sibling++)
    {
        for (u32 apic = sibling; apic < 0x3C; apic += 2)
        {
            if ((apic & 0xF) >= 0xC)
                continue;
            const std::vector<uint8_t> e = srat_cpu(apic >= 0x20 ? 1 : 0, apic, false, true);
            body.insert(body.end(), e.begin(), e.end());
        }
    }
    for (int i = 0; i < 144; i++)
    {
        const std::vector<uint8_t> e = srat_cpu(2, 0xFF, false, false);
        body.insert(body.end(), e.begin(), e.end());
    }
    const u64 GIB = 1ULL << 30;
    const std::vector<uint8_t> m0 = srat_memory(0, 0, 2 * GIB, 1);
    const std::vector<uint8_t> m1 = srat_memory(0, 4 * GIB, 126 * GIB, 1);
    const std::vector<uint8_t> m2 = srat_memory(1, 130 * GIB, 128 * GIB, 1);
    body.insert(body.end(), m0.begin(), m0.end());
    body.insert(body.end(), m1.begin(), m1.end());
    body.insert(body.end(), m2.begin(), m2.end());
    for (int i = 0; i < 30; i++)
    {
        const std::vector<uint8_t> e = srat_memory(0, 0, 0, 0);
        body.insert(body.end(), e.begin(), e.end());
    }
    return body;
}

/* An SRAT: CPUs of a few domains -- mostly ids the MADT may give, now and
   then their x2APIC entries, disabled ones, ids past what is kept -- and
   ranges of memory, mostly in order and apart, now and then touching,
   overlapping, empty or wrapping; a domain now and then far from the others,
   more domains than are kept, a structure cut, of no length, or shorter than
   its fields; or the X10DRi's. The revision is the caller's to set. */
std::vector<uint8_t> srat_body(fuzz::Input& in, bool& wide)
{
    if (in.chance(24))
    {
        wide = true;
        fuzz::reached("the X10DRi's SRAT");
        return newton_srat();
    }
    wide = in.boolean();
    std::vector<uint8_t> body(12, 0);
    body[0] = 1;
    const u32 domains = in.chance(32) ? 17 + in.below(4) : 1 + in.below(4);
    std::vector<u32> named;
    for (u32 i = 0; i < domains; i++)
        named.push_back(in.chance(16) ? in.u32() : (wide && in.chance(16) ? 0x100 * in.range(1, 3) : 0) + i);
    std::vector<std::vector<uint8_t>> entries;
    for (size_t n = in.chance(16) ? in.below(80) : in.below(12); n > 0; n--)
    {
        const u32 apic = in.chance(16) ? in.below(256) : in.below(16);
        entries.push_back(srat_cpu(named[in.below(named.size())], apic, in.chance(48), !in.chance(8)));
    }
    u64 at = in.chance(4) ? 0 : in.below(1ULL << 30);
    for (size_t n = in.chance(16) ? in.below(70) : in.below(6); n > 0; n--)
    {
        u64 len = (1ULL << 20) * in.range(1, 1 << 12);
        if (in.chance(16))
            len = in.chance(128) ? 0 : ~0ULL - in.below(1 << 20);
        u64 base = at;
        if (in.chance(12))
            base = at - std::min<u64>(at, in.below(1ULL << 28));
        entries.push_back(srat_memory(named[in.below(named.size())], base, len, in.chance(12) ? 0 : in.range(1, 7)));
        at = base + len + (in.chance(64) ? 0 : (1ULL << 20) * in.below(1 << 10));
    }
    if (in.chance(16))
    {
        /* Another kind's: a GICC's, a generic initiator's */
        std::vector<uint8_t> other = fuzz::noise(in.u32(), in.range(2, 40));
        other[0] = static_cast<uint8_t>(in.range(3, 6));
        other[1] = static_cast<uint8_t>(other.size());
        entries.push_back(other);
    }
    for (size_t i = entries.size(); i > 1; i--)
    {
        if (in.chance(64))
            std::swap(entries[i - 1], entries[in.below(i)]);
    }
    for (const auto& e : entries)
        body.insert(body.end(), e.begin(), e.end());
    if (in.chance(16) && body.size() > 12)
    {
        /* Damaged: an entry of no length, one past the end, or the table cut
           in one */
        const size_t i = 12 + in.below(body.size() - 12);
        if (in.boolean())
            body[i] = static_cast<uint8_t>(in.below(3));
        else
            body.resize(i);
        fuzz::reached("an SRAT damaged");
    }
    return body;
}

/* A SLIT: a locality a domain, a diagonal of 10 and more across mostly; now
   and then a distance under 10, a diagonal that is not 10, more localities
   than the table has bytes for, or none; or the X10DRi's */
std::vector<uint8_t> slit_body(fuzz::Input& in, bool newton)
{
    std::vector<uint8_t> body;
    u64 count = newton ? 2 : in.range(1, 5);
    put(body, 0, count, 8);
    for (u64 i = 0; i < count; i++)
    {
        for (u64 j = 0; j < count; j++)
            body.push_back(static_cast<uint8_t>(i == j ? 10 : newton ? 21 : 10 + in.below(50)));
    }
    if (!newton && in.chance(32))
    {
        body[8 + in.below(count * count)] = static_cast<uint8_t>(in.below(10));
        fuzz::reached("a SLIT that does not hold");
    }
    if (!newton && in.chance(16))
    {
        put(body, 0, in.chance(64) ? 0 : in.chance(128) ? count + 1 : in.u64(), 8);
        fuzz::reached("a SLIT of more localities than bytes");
    }
    return body;
}

/* An MCFG: segment 0's window mostly, others before it, a window not a MiB
   aligned, past the address space, of no buses; or Hertz's */
std::vector<uint8_t> mcfg_body(fuzz::Input& in)
{
    if (in.chance(8))
    {
        fuzz::reached("Hertz's MCFG");
        return std::vector<uint8_t>(HERTZ_MCFG, HERTZ_MCFG + sizeof(HERTZ_MCFG));
    }
    std::vector<uint8_t> body = fuzz::noise(in.u32(), 8);
    for (size_t n = in.chance(16) ? in.below(6) : in.range(1, 2); n > 0; n--)
    {
        std::vector<uint8_t> e(16, 0);
        u64 base = in.chance(4) ? 0xB0000000ULL : 0xE0000000ULL;
        if (in.chance(16))
            base = in.chance(4) ? (in.u64() & ~0xFFFFFULL) >> in.below(40) : in.u64() >> in.below(64);
        put(e, 0, base, 8);
        put(e, 8, in.chance(16) ? in.u16() : 0, 2);
        e[10] = in.chance(16) ? in.u8() : 0;
        e[11] = in.chance(16) ? in.u8() : 0xFF;
        body.insert(body.end(), e.begin(), e.end());
    }
    if (in.chance(16))
        body.resize(in.below(body.size() + 1));
    return body;
}

/* Where a table goes: below 4 GiB, or for an XSDT's anywhere; now and then
   with its header across a page's end, or over another table */
struct Placer
{
    fuzz::Input& in;
    bool high;
    u64 next;
    std::vector<u64> placed;

    u64 place(size_t len)
    {
        u64 at;
        if (!placed.empty() && in.chance(8))
        {
            at = placed[in.below(placed.size())] + 4 * in.below(16);
            fuzz::reached("a table over another");
        }
        else if (high && in.chance(64))
        {
            at = 0x100000000ULL + (in.below(1ULL << 20) << 12) + 4 * in.below(1024);
            fuzz::reached("a table above 4 GiB");
        }
        else
        {
            at = next + 4 * in.below(64);
            if (in.chance(32))
                at = ((at + PAGE_BYTES) & ~(PAGE_BYTES - 1)) - 4 * in.range(1, 8);
            next = (at + len + 4) & ~3ULL;
        }
        placed.push_back(at);
        return at;
    }
};

/* ---- the reader: acpi.h's account of a machine ---- */

struct Override
{
    u8 irq;
    u32 gsi;
    u16 flags;
};

struct Scope
{
    u8 type;
    u8 id;
    u8 bus;
    std::vector<std::pair<u8, u8>> path;
};

struct Unit
{
    u64 base;
    u16 segment;
    bool all;
    u8 size;
    std::vector<Scope> scopes;
};

struct Region
{
    u64 base;
    u64 limit;
    u16 segment;
    std::vector<Scope> scopes;
};

/* What the reader makes of the SRAT and the SLIT: what Numa is told */
struct NumaSaid
{
    /* A structure cut, of no length, or shorter than its fields: one node,
       whatever else was said */
    bool refused = false;
    /* More domains or ranges than kept, a CPU in two domains: one node */
    bool overflow = false;
    /* Ascending */
    std::vector<u32> domains;
    /* APIC id -> domain */
    std::map<ulong, u32> cpu;
    struct Range
    {
        u64 base;
        u64 end;
        u32 domain;
    };
    std::vector<Range> ranges;
    bool slit = false;
    /* By the domains' places */
    std::vector<std::vector<u8>> dist;
};

struct Expected
{
    bool ok = false;
    NumaSaid numa;
    bool dmar = false;
    bool dmar_whole = false;
    u8 dmar_width = 0;
    u8 dmar_flags = 0;
    std::vector<Unit> units;
    std::vector<Region> regions;
    u64 mcfg_base = 0;
    u8 mcfg_start = 0;
    u8 mcfg_end = 0;
    u64 lapic = 0;
    u64 io_apic = 0;
    std::vector<ulong> cpus;
    std::vector<Override> overrides;
    ulong pm1a = 0;
    ulong pm1b = 0;
    u64 dsdt = 0;
    bool s5 = false;
    u8 s5_a = 0;
    u8 s5_b = 0;
    bool reset = false;
    ulong reset_port = 0;
    u8 reset_value = 0;
    u8 century = 0;
    ulong hpet_base = 0;
    u16 hpet_tick = 0;
    bool wdat = false;
};

const u64 HDR = sizeof(Acpi::ACPISDTHeader);

/* An RSDP's 36 bytes, zeros past what there is: the root it names */
bool rsdp_names(const std::vector<uint8_t>& r, u64& root, bool& xsdt)
{
    if (memcmp(r.data(), "RSD PTR ", 8) != 0)
        return false;
    uint8_t sum = 0;
    for (size_t i = 0; i < 20; i++)
        sum = static_cast<uint8_t>(sum + r[i]);
    if (sum != 0)
        return false;
    if (r[15] >= 2)
    {
        for (size_t i = 20; i < 36; i++)
            sum = static_cast<uint8_t>(sum + r[i]);
        if (sum != 0)
            return false;
    }
    u64 x = 0;
    for (int i = 7; i >= 0; i--)
        x = (x << 8) | r[24 + i];
    if (r[15] >= 2 && x != 0)
    {
        root = x;
        xsdt = true;
    }
    else
    {
        root = r[16] | (r[17] << 8) | (r[18] << 16) | (static_cast<u64>(r[19]) << 24);
        xsdt = false;
    }
    return root != 0;
}

/* The legacy search: at 16-byte steps, an RSDP whole within the range and
   within one page -- the kernel maps a page at a time */
bool scan(u64 start, u64 end, u64& root, bool& xsdt)
{
    for (u64 a = start; a < end; a += 16)
    {
        u64 limit = std::min<u64>((a & ~(PAGE_BYTES - 1)) + PAGE_BYTES, end);
        if (a + 20 > limit || !is(a, "RSD PTR "))
            continue;
        if (peek(a + 15) >= 2 && a + 36 > limit)
            continue;
        std::vector<uint8_t> r(36);
        for (size_t i = 0; i < r.size(); i++)
            r[i] = peek(a + i);
        if (rsdp_names(r, root, xsdt))
            return true;
    }
    return false;
}

bool find_root(u64& root, bool& xsdt)
{
    const auto& tag = kernel::grub::rsdp;
    if (tag.size() >= 20)
    {
        std::vector<uint8_t> r(36, 0);
        std::copy(tag.begin(), tag.begin() + std::min<size_t>(tag.size(), 36), r.begin());
        if (rsdp_names(r, root, xsdt))
            return true;
    }
    u64 ebda = read(0x40E, 2) << 4;
    if (ebda >= 0x80000 && ebda < 0xA0000 && scan(ebda, ebda + 1024, root, xsdt))
        return true;
    return scan(0xE0000, 0x100000, root, xsdt);
}

/* The table at phys can be mapped whole: its length, or 0 */
u64 mappable(u64 pa)
{
    if (pa > MAX_PHYS - HDR)
        return 0;
    u64 len = read(pa + 4, 4);
    if (len < HDR || len > MAX_TABLE_LENGTH || len > MAX_PHYS - pa)
        return 0;
    return len;
}

bool read_madt(u64 madt, u64 len, Expected& e)
{
    const u64 body = madt + HDR;
    if (len < HDR + 8)
        return false;
    e.lapic = read(body, 4);
    if (e.lapic & (PAGE_BYTES - 1))
        return false;

    bool io_apic = false;
    u32 io_apic_base = 0;
    const u64 end = madt + len;
    for (u64 p = body + 8; p + 2 <= end && p + peek(p + 1) <= end; p += peek(p + 1))
    {
        const uint8_t type = peek(p), l = peek(p + 1);
        if (l == 0)
            break;
        if (type == 0 || type == 9)
        {
            if (l < (type == 9 ? 16 : 8))
                return false;
            ulong id = type == 9 ? read(p + 4, 4) : peek(p + 3);
            bool enabled = read(p + (type == 9 ? 8 : 4), 4) & 1;
            if (enabled && id != ~0U && std::find(e.cpus.begin(), e.cpus.end(), id) == e.cpus.end())
            {
                if (id == 0)
                    e.cpus.insert(e.cpus.begin(), id);
                else if (e.cpus.size() < MAX_CPUS - (e.cpus.empty() || e.cpus.front() != 0))
                    e.cpus.push_back(id);
            }
        }
        else if (type == 1)
        {
            if (l < 12)
                return false;
            u64 addr = read(p + 4, 4);
            u32 base = static_cast<u32>(read(p + 8, 4));
            if ((addr & (PAGE_BYTES - 1)) > PAGE_BYTES - Acpi::IO_APIC_REGISTER_BYTES)
            {
                fuzz::reached("an IO-APIC across its page");
                continue;
            }
            /* The one at GSI 0 the driver can drive, else the first */
            if (io_apic && (io_apic_base == 0 || base != 0))
                continue;
            if (io_apic)
                fuzz::reached("the IO-APIC at GSI 0 after another");
            io_apic = true;
            io_apic_base = base;
            e.io_apic = addr;
        }
        else if (type == 2)
        {
            if (l < 10)
                return false;
            Override o = {peek(p + 3), static_cast<u32>(read(p + 4, 4)), static_cast<u16>(read(p + 8, 2))};
            bool again = false;
            for (auto& x : e.overrides)
                again |= x.irq == o.irq;
            if (!again && o.gsi <= 0xFF && e.overrides.size() < 64)
                e.overrides.push_back(o);
        }
    }
    return io_apic;
}

void read_fadt(u64 fadt, u64 len, Expected& e)
{
    const u64 body = fadt + HDR, body_len = len - HDR;
    if (body_len >= 32)
        e.pm1a = read(body + 28, 4);
    if (body_len >= 93 && (read(body + 76, 4) & (1u << 10)) && peek(body + 80) == 1)
    {
        e.reset = true;
        e.reset_port = read(body + 84, 8);
        e.reset_value = peek(body + 92);
    }
    if (body_len >= 73)
        e.century = peek(body + 72);
    if (body_len >= 36)
        e.pm1b = read(body + 32, 4);
    if (body_len >= 8)
        e.dsdt = read(body + 4, 4);
    if (body_len >= 112 && read(body + 104, 8) != 0)
    {
        e.dsdt = read(body + 104, 8);
        fuzz::reached("a DSDT by X_DSDT");
    }
}

/* AML copied out of the table, read a byte at a time: past what there is of
   it every byte is 0, and that it ran out is kept */
struct Aml
{
    std::vector<uint8_t> bytes;
    size_t at = 0;
    bool ran_out = false;

    uint8_t take()
    {
        if (at >= bytes.size())
        {
            ran_out = true;
            return 0;
        }
        return bytes[at++];
    }
};

/* Whether the AML at p, of a table that ends at end, is a \_S5 this
   kernel reads (acpi.h): its sleep types, and how many bytes were read */
bool s5_at(u64 p, u64 end, u8& a, u8& b, u64& len)
{
    Aml w;
    for (u64 q = p; q < end && w.bytes.size() < 16; q++)
        w.bytes.push_back(peek(q));

    if (w.take() != 0x08)
        return false;
    if (w.at < w.bytes.size() && w.bytes[w.at] == 0x5C)
        w.at++;
    for (const char* c = "_S5_"; *c != 0; c++)
    {
        if (w.take() != static_cast<uint8_t>(*c))
            return false;
    }
    if (w.take() != 0x12)
        return false;

    /* The package, from its length's first byte to where that length says
       it ends: no more of it is the package's to read */
    const size_t start = w.at;
    const uint8_t lead = w.take();
    size_t length = (lead >> 6) ? (lead & 0x0F) : (lead & 0x3F);
    for (int k = 0; k < (lead >> 6); k++)
        length |= static_cast<size_t>(w.take()) << (4 + 8 * k);
    if (w.ran_out)
        return false;
    if (start + length < w.bytes.size())
        w.bytes.resize(start + length);

    if (w.take() < 2)
        return false;
    u8 type[2] = {0, 0};
    for (u8& t : type)
    {
        const uint8_t op = w.take();
        if (op == 0x0A)
            t = w.take();
        else if (op <= 1)
            t = op;
        else
            return false;
        if (t > 7)
            return false;
    }
    if (w.ran_out)
        return false;

    a = type[0];
    b = type[1];
    len = w.at;
    return true;
}

void read_dsdt(Expected& e)
{
    const u64 dsdt = e.dsdt;
    if (dsdt == 0)
    {
        fuzz::reached("a FADT naming no DSDT");
        return;
    }
    if (dsdt > MAX_PHYS - HDR || !is(dsdt, "DSDT"))
    {
        fuzz::reached("a DSDT that is none");
        return;
    }
    const u64 len = read(dsdt + 4, 4);
    if (len < HDR || len > MAX_DSDT_LENGTH || len > MAX_PHYS - dsdt)
    {
        fuzz::reached("a DSDT of a length not to be read");
        return;
    }
    if (len > MAX_DSDT_LENGTH - PAGE_BYTES)
        fuzz::reached("a DSDT as long as one may be");

    /* The first, a page at a time: one never written holds no name's start */
    const u64 end = dsdt + len;
    for (u64 page = (dsdt + HDR) & ~(PAGE_BYTES - 1); page < end; page += PAGE_BYTES)
    {
        auto it = phys.find(page);
        if (it == phys.end())
            continue;
        const u64 from = std::max<u64>(page, dsdt + HDR), to = std::min<u64>(page + PAGE_BYTES, end);
        for (u64 p = from; p < to; p++)
        {
            u64 read_len = 0;
            if (it->second[p - page] != 0x08 || !s5_at(p, end, e.s5_a, e.s5_b, read_len))
                continue;
            e.s5 = true;
            fuzz::reached("a \\_S5");
            if ((p & ~(PAGE_BYTES - 1)) != ((p + read_len - 1) & ~(PAGE_BYTES - 1)))
                fuzz::reached("a \\_S5 across a page's end");
            if (read_len == Acpi::S5_MAX_BYTES && ((p + 1) & (PAGE_BYTES - 1)) == 0)
                fuzz::reached("the longest \\_S5 there is, begun in a page's last byte");
            if (p + read_len == end)
                fuzz::reached("a \\_S5 at the DSDT's very end");
            if (e.s5_a > 1 || e.s5_b > 1)
                fuzz::reached("a \\_S5 of sleep types past 1");
            return;
        }
    }
    fuzz::reached("a DSDT with no \\_S5 to read");
}

void read_hpet(u64 hpet, u64 len, Expected& e)
{
    const u64 body = hpet + HDR;
    if (len < HDR + 20 || peek(body + 4) != 0)
        return;
    e.hpet_base = read(body + 8, 8);
    e.hpet_tick = static_cast<u16>(read(body + 17, 2));
}

void read_wdat(u64 wdat, u64 len, Expected& e)
{
    const u64 body = wdat + HDR;
    if (len < HDR + 32)
        return;
    u64 entries = std::min<u64>(read(body + 28, 4), (len - HDR - 32) / 24);
    for (u64 i = 0; i < entries; i++)
    {
        u64 entry = body + 32 + 24 * i;
        if (peek(entry + 4) == 1 && read(entry + 8, 8) == 0x70)
            return;
    }
    e.wdat = true;
}

/* The scopes in [at, end): false where one is cut, is of a length not six
   bytes and a path, has more hops than acpi.h keeps, or is one more than it
   keeps -- those before it kept all the same */
bool read_scopes(u64 at, u64 end, std::vector<Scope>& scopes)
{
    while (at < end)
    {
        if (end - at < 6)
            return false;
        const u64 len = peek(at + 1);
        if (len < 6 || len > end - at || (len - 6) % 2 != 0 || (len - 6) / 2 > Acpi::MAX_DMAR_PATH ||
            scopes.size() >= Acpi::MAX_DMAR_SCOPES)
            return false;
        Scope s = {peek(at), peek(at + 4), peek(at + 5), {}};
        for (u64 h = 0; h < (len - 6) / 2; h++)
            s.path.push_back({peek(at + 6 + 2 * h), peek(at + 7 + 2 * h)});
        scopes.push_back(s);
        at += len;
    }
    return true;
}

void read_dmar(u64 dmar, u64 len, Expected& e)
{
    if (len < HDR + 12)
        return;
    e.dmar = true;
    e.dmar_whole = true;
    const u8 haw = peek(dmar + HDR);
    e.dmar_width = (haw >= 63) ? 64 : static_cast<u8>(haw + 1);
    e.dmar_flags = peek(dmar + HDR + 1);
    for (u64 at = HDR + 12; at < len; )
    {
        if (len - at < 4)
        {
            e.dmar_whole = false;
            return;
        }
        const u64 type = read(dmar + at, 2), s_len = read(dmar + at + 2, 2);
        if (s_len < 4 || s_len > len - at)
        {
            e.dmar_whole = false;
            return;
        }
        const u64 s = dmar + at;
        at += s_len;
        if (type == 0)
        {
            if (s_len < 16 || e.units.size() >= Acpi::MAX_DMAR_UNITS)
            {
                e.dmar_whole = false;
                continue;
            }
            Unit u = {read(s + 8, 8), static_cast<u16>(read(s + 6, 2)), (peek(s + 4) & 1) != 0, peek(s + 5), {}};
            if (!read_scopes(s + 16, s + s_len, u.scopes))
                e.dmar_whole = false;
            e.units.push_back(u);
        }
        else if (type == 1)
        {
            if (s_len < 24 || e.regions.size() >= Acpi::MAX_DMAR_RESERVED)
            {
                e.dmar_whole = false;
                continue;
            }
            Region r = {read(s + 8, 8), read(s + 16, 8), static_cast<u16>(read(s + 6, 2)), {}};
            if (!read_scopes(s + 24, s + s_len, r.scopes))
                e.dmar_whole = false;
            e.regions.push_back(r);
        }
    }
}

void read_mcfg(u64 mcfg, u64 len, Expected& e)
{
    if (len < HDR + 8)
        return;
    for (u64 i = 0; i < (len - HDR - 8) / 16; i++)
    {
        const u64 at = mcfg + HDR + 8 + 16 * i;
        const u64 base = read(at, 8), segment = read(at + 8, 2);
        const u8 start = peek(at + 10), end = peek(at + 11);
        const u64 span = static_cast<u64>(end + 1) << 20;
        if (segment != 0 || base == 0 || start > end || (base & 0xFFFFF) != 0 || base > MAX_PHYS ||
            span > MAX_PHYS - base)
            continue;
        e.mcfg_base = base;
        e.mcfg_start = start;
        e.mcfg_end = end;
        return;
    }
}

/* A kept scope against the reader's */
bool same_scopes(const Acpi::DmarScope* kept, size_t count, const std::vector<Scope>& scopes)
{
    if (count != scopes.size())
        return false;
    for (size_t i = 0; i < count; i++)
    {
        const Acpi::DmarScope& k = kept[i];
        const Scope& s = scopes[i];
        if (k.type != s.type || k.enumeration_id != s.id || k.start_bus != s.bus || k.path_length != s.path.size())
            return false;
        for (size_t h = 0; h < Acpi::MAX_DMAR_PATH; h++)
        {
            const std::pair<u8, u8> hop = (h < s.path.size()) ? s.path[h] : std::pair<u8, u8>(0, 0);
            if (k.path[h][0] != hop.first || k.path[h][1] != hop.second)
                return false;
        }
    }
    return true;
}

/* A domain among those said, in its place: false when there are as many as
   Numa keeps and it is not one of them */
bool numa_domain(NumaSaid& n, u32 domain)
{
    auto it = std::lower_bound(n.domains.begin(), n.domains.end(), domain);
    if (it != n.domains.end() && *it == domain)
        return true;
    if (n.domains.size() == Numa::MAX_NODES)
        return false;
    n.domains.insert(it, domain);
    return true;
}

void read_srat(u64 srat, u64 len, Expected& e)
{
    NumaSaid& n = e.numa;
    if (len < HDR + 12)
    {
        n.refused = true;
        return;
    }
    const bool wide = peek(srat + 8) >= 2;
    for (u64 at = HDR + 12; at < len;)
    {
        if (len - at < 2)
        {
            n.refused = true;
            break;
        }
        const u64 st = srat + at;
        const u8 type = peek(st);
        const u64 st_len = peek(st + 1);
        if (st_len < 2 || st_len > len - at)
        {
            n.refused = true;
            break;
        }
        at += st_len;
        if (type == 0 || type == 2)
        {
            const bool x2 = (type == 2);
            if (st_len < (x2 ? 24u : 16u))
            {
                n.refused = true;
                continue;
            }
            if ((read(st + (x2 ? 12 : 4), 4) & 1) == 0)
                continue;
            u32 domain = x2 ? static_cast<u32>(read(st + 4, 4)) : peek(st + 2);
            if (!x2 && wide)
                domain |= static_cast<u32>(read(st + 9, 3)) << 8;
            const u64 apic = x2 ? read(st + 8, 4) : peek(st + 3);
            const auto pos = std::find(e.cpus.begin(), e.cpus.end(), apic);
            if (pos == e.cpus.end())
                continue;
            if (!numa_domain(n, domain))
            {
                n.overflow = true;
                continue;
            }
            const ulong index = pos - e.cpus.begin();
            auto it = n.cpu.find(index);
            if (it != n.cpu.end() && it->second != domain)
            {
                n.overflow = true;
                continue;
            }
            n.cpu[index] = domain;
        }
        else if (type == 1)
        {
            if (st_len < 40)
            {
                n.refused = true;
                continue;
            }
            if ((read(st + 28, 4) & 1) == 0)
                continue;
            const u32 domain = static_cast<u32>(read(st + 2, 4));
            const u64 base = read(st + 8, 8);
            const u64 length = read(st + 16, 8);
            if (length == 0 || base > ~0ULL - length)
                continue;
            if (!numa_domain(n, domain))
            {
                n.overflow = true;
                continue;
            }
            if (n.ranges.size() == Numa::MAX_RANGES)
            {
                n.overflow = true;
                continue;
            }
            n.ranges.push_back({base, base + length, domain});
        }
    }
}

void read_slit(u64 slit, u64 len, Expected& e)
{
    NumaSaid& n = e.numa;
    if (len < HDR + 8 || n.domains.empty())
        return;
    const u64 count = read(slit + HDR, 8);
    const u64 room = len - HDR - 8;
    if (count == 0 || count > room || count * count > room)
        return;
    for (u32 d : n.domains)
    {
        if (d >= count)
            return;
    }
    n.slit = true;
    n.dist.assign(n.domains.size(), std::vector<u8>(n.domains.size(), 0));
    for (size_t i = 0; i < n.domains.size(); i++)
    {
        for (size_t j = 0; j < n.domains.size(); j++)
            n.dist[i][j] = peek(slit + HDR + 8 + n.domains[i] * count + n.domains[j]);
    }
}

/* What Numa is to be once sealed over the CPUs the MADT gave: one node where
   the tables did not hold together, or named one domain or none */
struct NumaWant
{
    ulong nodes = 1;
    std::map<ulong, ulong> cpu_node;
    std::vector<NumaSaid::Range> ranges;
    std::vector<ulong> range_node;
    std::vector<std::vector<ulong>> dist;
    std::vector<std::vector<ulong>> fallback;
};

ulong domain_place(const NumaSaid& n, u32 domain)
{
    return static_cast<ulong>(std::lower_bound(n.domains.begin(), n.domains.end(), domain) - n.domains.begin());
}

NumaWant numa_want(const NumaSaid& n, const std::vector<ulong>& cpus)
{
    NumaWant w;
    if (n.refused || n.overflow)
        return w;
    std::vector<NumaSaid::Range> sorted = n.ranges;
    std::stable_sort(sorted.begin(), sorted.end(),
        [](const NumaSaid::Range& a, const NumaSaid::Range& b) { return a.base < b.base; });
    std::vector<NumaSaid::Range> kept;
    for (const auto& r : sorted)
    {
        if (!kept.empty())
        {
            NumaSaid::Range& last = kept.back();
            if (r.base < last.end && r.domain != last.domain)
                return w;
            if (r.base <= last.end && r.domain == last.domain)
            {
                last.end = std::max(last.end, r.end);
                continue;
            }
        }
        kept.push_back(r);
    }
    if (n.domains.size() <= 1)
        return w;

    w.nodes = n.domains.size();
    for (ulong c : cpus)
    {
        auto it = n.cpu.find(c);
        w.cpu_node[c] = (it == n.cpu.end()) ? 0 : domain_place(n, it->second);
    }
    w.ranges = kept;
    for (const auto& r : kept)
        w.range_node.push_back(domain_place(n, r.domain));

    bool holds = n.slit;
    for (size_t i = 0; holds && i < w.nodes; i++)
    {
        for (size_t j = 0; holds && j < w.nodes; j++)
            holds = (i == j) ? n.dist[i][j] == Numa::LOCAL_DISTANCE : n.dist[i][j] >= Numa::LOCAL_DISTANCE;
    }
    w.dist.assign(w.nodes, std::vector<ulong>(w.nodes, 0));
    for (size_t i = 0; i < w.nodes; i++)
    {
        for (size_t j = 0; j < w.nodes; j++)
            w.dist[i][j] = holds ? n.dist[i][j] : (i == j ? Numa::LOCAL_DISTANCE : Numa::REMOTE_DISTANCE);
    }
    w.fallback.assign(w.nodes, std::vector<ulong>());
    for (ulong a = 0; a < w.nodes; a++)
    {
        std::vector<ulong>& f = w.fallback[a];
        for (ulong b = 0; b < w.nodes; b++)
        {
            if (b != a)
                f.push_back(b);
        }
        std::stable_sort(f.begin(), f.end(), [&](ulong x, ulong y) { return w.dist[a][x] < w.dist[a][y]; });
        f.insert(f.begin(), a);
    }
    return w;
}

/* Numa sealed over the CPUs the CPU table took, held to what the reader made
   of the tables */
void check_numa(const Expected& e)
{
    auto& numa = Numa::get_instance();
    CpuSet mask;
    for (ulong c : kernel::inserted)
        mask |= CpuSet::one(c);
    numa.seal(mask);
    const NumaWant w = numa_want(e.numa, kernel::inserted);

    INVARIANT(numa.get_node_count() == w.nodes, "%lu nodes, where the tables make %lu", numa.get_node_count(),
        w.nodes);
    for (ulong c : kernel::inserted)
    {
        const ulong want = (w.nodes == 1) ? 0 : w.cpu_node.at(c);
        INVARIANT(numa.get_cpu_node(c) == want, "CPU %lu is node %lu's, not %lu", c, numa.get_cpu_node(c), want);
    }
    if (w.nodes == 1)
    {
        for (const auto& r : e.numa.ranges)
            INVARIANT(numa.get_phys_node(r.base) == 0, "0x%llx is node %lu's on a machine of one node", (ull)r.base,
                numa.get_phys_node(r.base));
        if (e.numa.refused || e.numa.overflow)
            fuzz::reached("an SRAT set aside: one node");
        return;
    }

    INVARIANT(numa.get_range_count() == w.ranges.size(), "%lu ranges kept, where the SRAT's are %zu",
        numa.get_range_count(), w.ranges.size());
    for (size_t i = 0; i < w.ranges.size(); i++)
    {
        ulong base = 0;
        ulong end = 0;
        ulong node = 0;
        INVARIANT(numa.get_range(i, base, end, node) && base == w.ranges[i].base && end == w.ranges[i].end &&
            node == w.range_node[i], "range %zu is 0x%lx-0x%lx node %lu, not 0x%llx-0x%llx node %lu", i, base, end,
            node, (ull)w.ranges[i].base, (ull)w.ranges[i].end, w.range_node[i]);
        INVARIANT(numa.get_phys_node(base) == node && numa.get_phys_node(end - 1) == node,
            "range %zu's ends are not node %lu's", i, node);
        const bool next_starts = (i + 1 < w.ranges.size()) && w.ranges[i + 1].base == end;
        if (!next_starts && end != 0)
            INVARIANT(numa.get_phys_node(end) == 0, "0x%lx, past range %zu, is node %lu's", end, i,
                numa.get_phys_node(end));
    }
    for (ulong a = 0; a < w.nodes; a++)
    {
        for (ulong b = 0; b < w.nodes; b++)
        {
            INVARIANT(numa.get_distance(a, b) == w.dist[a][b], "distance %lu-%lu is %lu, not %lu", a, b,
                (ulong)numa.get_distance(a, b), w.dist[a][b]);
            INVARIANT(numa.get_fallback(a, b) == w.fallback[a][b], "node %lu's fallback %lu is %lu, not %lu", a, b,
                numa.get_fallback(a, b), w.fallback[a][b]);
        }
    }
    fuzz::reached(w.nodes == 2 ? "two nodes" : "more than two nodes");
    if (e.numa.slit)
        fuzz::reached("distances from a SLIT");
}

Expected read_machine()
{
    Expected e;
    u64 root = 0;
    bool xsdt = false;
    if (!find_root(root, xsdt))
        return e;
    u64 root_len = mappable(root);
    if (root_len <= HDR || !is(root, xsdt ? "XSDT" : "RSDT"))
        return e;

    /* The first of each kind read that can be mapped */
    static const char* const KINDS[] = {"APIC", "FACP", "HPET", "WDAT", "DMAR", "MCFG", "SRAT", "SLIT"};
    static_assert(sizeof(KINDS) / sizeof(KINDS[0]) == Acpi::MAX_TABLES, "a kind for each table read");
    u64 table[Acpi::MAX_TABLES] = {}, len[Acpi::MAX_TABLES] = {};
    const int size = xsdt ? 8 : 4;
    for (u64 i = 0; i < (root_len - HDR) / size; i++)
    {
        u64 at = read(root + HDR + i * size, size);
        if (at > MAX_PHYS - HDR)
            continue;
        for (size_t k = 0; k < Acpi::MAX_TABLES; k++)
        {
            if (len[k] == 0 && is(at, KINDS[k]) && mappable(at) != 0)
            {
                table[k] = at;
                len[k] = mappable(at);
            }
        }
    }

    if (len[0] == 0 || !read_madt(table[0], len[0], e))
        return e;
    if (len[1] != 0)
        read_fadt(table[1], len[1], e);
    if (len[2] != 0)
        read_hpet(table[2], len[2], e);
    if (len[3] != 0)
        read_wdat(table[3], len[3], e);
    if (len[4] != 0)
        read_dmar(table[4], len[4], e);
    if (len[5] != 0)
        read_mcfg(table[5], len[5], e);
    if (len[6] != 0)
        read_srat(table[6], len[6], e);
    if (len[7] != 0)
        read_slit(table[7], len[7], e);
    read_dsdt(e);
    e.ok = true;
    return e;
}

/* ---- the run ---- */

void run(fuzz::Input& in)
{
    const bool xsdt = in.boolean();
    Placer place = {in, xsdt, 0x7FE00000, {}};

    /* The tables: the four this kernel reads, each now and then as long as
       a table may be, and what else a firmware lists -- seconds of the four
       among them, mostly after the first */
    struct Table
    {
        std::string name;
        std::vector<uint8_t> bytes;
    };

    /* The DSDT first, for the FADT to name: a few pages of AML, at times
       many; its length now and then not what was written of it -- as long
       as one may be, most of it then pages nobody wrote, or longer, or
       short of a header -- with a \_S5 in it, mostly one, anywhere: at
       times across a page's end, or cut by the table's */
    u64 dsdt_at = 0;
    if (!in.chance(16))
    {
        const size_t built = in.chance(32) ? in.below(40 * PAGE_BYTES) : in.below(3 * PAGE_BYTES);
        std::vector<uint8_t> dsdt = sdt(in.chance(4) ? "SSDT" : "DSDT", fuzz::noise(in.u32(), built));
        u64 claimed = dsdt.size();
        if (in.chance(8))
        {
            claimed = in.boolean() ? MAX_DSDT_LENGTH - in.below(PAGE_BYTES) : in.boolean() ?
                MAX_DSDT_LENGTH + 1 + in.below(64) : in.below(HDR);
            put(dsdt, 4, claimed, 4);
        }
        const u64 reserved = std::min<u64>(std::max<u64>(claimed, dsdt.size()), MAX_DSDT_LENGTH);
        dsdt_at = place.place(reserved);
        poke(dsdt_at, dsdt);
        fuzz::say("DSDT at 0x%llx, %zu bytes written, length %llu", (ull)dsdt_at, dsdt.size(), (ull)claimed);

        const u64 body_at = dsdt_at + HDR, body_end = dsdt_at + reserved;
        for (size_t n = in.chance(32) ? in.below(4) : 1; n > 0 && body_end > body_at; n--)
        {
            const std::vector<uint8_t> name = s5_name(in);
            u64 at = body_at + in.below(body_end - body_at);
            if (in.chance(64))
            {
                /* Across a page's end: one of the table's */
                const u64 first = (body_at + PAGE_BYTES) & ~(PAGE_BYTES - 1);
                const u64 ends = (body_end > first) ? (body_end - first) / PAGE_BYTES + 1 : 1;
                /* Its first byte the page's last, as often as anywhere else */
                at = first + PAGE_BYTES * in.below(ends) - (in.chance(64) ? 1 : in.range(1, name.size() - 1));
            }
            else if (in.chance(24))
            {
                /* At the table's end, to its last byte or cut by it */
                at = body_end - std::min<u64>(body_end - body_at, name.size() - in.below(4));
            }
            if (at < body_at)
                at = body_at;
            poke(at, name);
            fuzz::say("a name at 0x%llx, %zu bytes", (ull)at, name.size());
        }
    }

    std::vector<Table> tables;
    if (!in.chance(8))
        tables.push_back({"APIC", sdt("APIC", madt_body(in))});
    if (!in.chance(64))
        tables.push_back({"FACP", sdt("FACP", fadt_body(in, dsdt_at))});
    if (in.boolean())
        tables.push_back({"HPET", sdt("HPET", hpet_body(in))});
    if (in.chance(96))
        tables.push_back({"WDAT", sdt("WDAT", wdat_body(in))});
    if (in.boolean())
        tables.push_back({"DMAR", sdt("DMAR", dmar_body(in))});
    if (in.boolean())
        tables.push_back({"MCFG", sdt("MCFG", mcfg_body(in))});
    if (in.boolean())
    {
        bool wide = false;
        std::vector<uint8_t> srat = sdt("SRAT", srat_body(in, wide));
        srat[8] = wide ? 3 : 1;
        const bool newton = srat.size() == sizeof(Acpi::ACPISDTHeader) + 12 + 192 * 16 + 33 * 40;
        tables.push_back({"SRAT", srat});
        if (!in.chance(8))
            tables.push_back({"SLIT", sdt("SLIT", slit_body(in, newton))});
    }
    for (auto& t : tables)
    {
        if (in.chance(8))
        {
            t.bytes.resize(MAX_TABLE_LENGTH - (in.boolean() ? 0 : in.below(PAGE_BYTES)), 0);
            put(t.bytes, 4, t.bytes.size(), 4);
            fuzz::reached("a table as long as one may be");
        }
    }
    static const char* const OTHERS[] = {"SSDT", "SSDT", "SSDT", "MCFG", "BGRT", "WAET", "SRAT", "DMAR",
                                         "APIC", "FACP", "HPET", "WDAT"};
    for (size_t n = in.chance(16) ? in.below(40) : in.below(6); n > 0; n--)
    {
        const char* name = in.pick(OTHERS);
        size_t len = in.chance(16) ? in.below(3 * PAGE_BYTES) : in.below(512);
        size_t at = in.chance(48) ? in.below(tables.size() + 1) : tables.size();
        tables.insert(tables.begin() + at, {name, sdt(name, fuzz::noise(in.u32(), len))});
    }
    if (in.chance(16))
    {
        /* One whose length is not a table's: short of its header, or longer
           than the kernel maps */
        const char* name = in.pick(OTHERS);
        std::vector<uint8_t> bad = sdt(name, {});
        put(bad, 4, in.boolean() ? in.below(HDR) : MAX_TABLE_LENGTH + 1 + in.below(in.chance(32) ? 1ULL << 31 : 64), 4);
        tables.insert(tables.begin() + in.below(tables.size() + 1), {name, bad});
        fuzz::reached("a table whose length is not a table's");
    }

    std::vector<u64> entries;
    for (auto& t : tables)
    {
        u64 at = place.place(t.bytes.size());
        poke(at, t.bytes);
        entries.push_back(at);
        fuzz::say("%s at 0x%llx, %zu bytes", t.name.c_str(), (ull)at, t.bytes.size());
    }
    for (size_t n = in.chance(16) ? in.range(1, 4) : 0; n > 0; n--)
    {
        /* An entry naming nothing, a table twice, or past the address space */
        u64 at = in.chance(64) ? MAX_PHYS - in.below(64) : in.chance(128) ? 0 : in.u64() >> in.below(64);
        if (!entries.empty() && in.boolean())
            at = entries[in.below(entries.size())];
        entries.insert(entries.begin() + in.below(entries.size() + 1), xsdt ? at : static_cast<u32>(at));
    }

    /* The root */
    std::vector<uint8_t> list;
    for (u64 at : entries)
        put(list, list.size(), at, xsdt ? 8 : 4);
    if (in.chance(4))
    {
        /* As long as a root may be: the rest of it names address 0 */
        list.resize(MAX_TABLE_LENGTH - HDR, 0);
        fuzz::reached("a root as long as one may be");
    }
    std::vector<uint8_t> root = sdt(in.chance(8) ? "RSDT" : xsdt ? "XSDT" : "RSDT", list);
    if (in.chance(8))
        root[0] = 'X';
    const u64 root_at = place.place(root.size());
    poke(root_at, root);

    /* The RSDP: where the search looks -- the Multiboot tag's copy, the
       EBDA, the BIOS area -- or where it does not, behind decoys */
    u8 revision = xsdt ? 2 : static_cast<u8>(in.chance(64) ? 2 : 0);
    u32 rsdt = xsdt ? (in.boolean() ? 0 : in.u32()) : static_cast<u32>(root_at);
    std::vector<uint8_t> rsdp = make_rsdp(revision, rsdt, xsdt ? root_at : 0);
    const u16 segment = in.chance(16) ? in.u16() : static_cast<u16>(0x9FC0 - 0x40 * in.below(0x20));
    const uint8_t bda[] = {static_cast<uint8_t>(segment), static_cast<uint8_t>(segment >> 8)};
    poke(0x40E, bda, sizeof(bda));
    const u64 ebda = static_cast<u64>(segment) << 4;
    for (size_t n = in.chance(32) ? in.range(1, 3) : 0; n > 0; n--)
    {
        /* A checksum that does not hold, or an RSDP naming no root */
        std::vector<uint8_t> decoy = in.boolean() ? make_rsdp(revision, 0, 0) : rsdp;
        if (decoy == rsdp || in.boolean())
            decoy[8 + in.below(decoy.size() - 8)] ^= static_cast<uint8_t>(in.range(1, 255));
        poke(in.boolean() ? ebda + 16 * in.below(8) : 0xE0000 + 16 * in.below(64), decoy);
        fuzz::reached("a decoy RSDP");
    }
    u64 where = in.below(8);
    if (where <= 2)
    {
        /* ACPI_OLD's copy is 20 bytes, ACPI_NEW's 36; a tag of another size,
           or a copy that does not hold -- where the search then looks for the
           RSDP in memory, as a firmware has it there too */
        static const size_t SIZES[] = {20, 36, 36, 36, 8, 19, 24, 40};
        size_t size = in.pick(SIZES);
        kernel::grub::rsdp = rsdp;
        kernel::grub::rsdp.resize(size, 0);
        if (in.chance(64))
            kernel::grub::rsdp[in.below(size)] ^= 0x40;
        std::vector<uint8_t> copy(36, 0);
        std::copy(rsdp.begin(), rsdp.begin() + std::min<size_t>(size, rsdp.size()), copy.begin());
        u64 named = 0;
        bool x = false;
        if (size >= 20 && rsdp_names(copy, named, x) && kernel::grub::rsdp == std::vector<uint8_t>(copy.begin(),
            copy.begin() + std::min<size_t>(size, 36)))
            fuzz::reached("an RSDP in the Multiboot tag");
        else
            where = in.chance(64) ? 7 : in.range(3, 6);
    }
    switch (where)
    {
    case 0:
    case 1:
    case 2:
        break;
    case 3:
    case 4:
        poke(ebda + 16 * in.below(66), rsdp);
        fuzz::reached("an RSDP in the EBDA");
        break;
    case 5:
    case 6:
        poke(0xE0000 + 16 * in.below(0x2000), rsdp);
        fuzz::reached("an RSDP in the BIOS area");
        break;
    default:
        poke(0xC0000 + 16 * in.below(0x2000), rsdp);
        break;
    }

    /* Damage, anywhere in what the parse reads */
    if (in.chance(32))
    {
        for (size_t n = in.range(1, 8); n > 0; n--)
        {
            u64 at = (in.chance(32) || entries.empty()) ? root_at : entries[in.below(entries.size())];
            uint8_t b = in.u8();
            poke((at + in.below(256)) & (MAX_PHYS - 1), &b, 1);
        }
        fuzz::reached("damage");
    }

    /* The window: whole, or refusing a mapping, or with little room */
    bool faulty = false;
    if (in.chance(32))
    {
        fail_at = static_cast<long>(in.below(64));
        faulty = true;
    }
    if (in.chance(16))
    {
        window = in.range(1, 40);
        faulty = true;
    }

    const Expected e = read_machine();
    fuzz::say("root 0x%llx, the reader says %s", (ull)root_at, e.ok ? "a machine" : "no machine");

    auto& acpi = Acpi::get_instance();
    stdlib::Error err = acpi.parse();
    fuzz::check_no_locks_held("the parse");

    /* Whichever way it ended: the tables let go of, and nothing of the
       window held but the APICs' pages -- and not those after a failure */
    bool table_kept = acpi.root_ != nullptr;
    for (auto* t : acpi.table_)
        table_kept |= t != nullptr;
    INVARIANT(!table_kept, "a table still mapped when the parse is done");
    if (err.ok())
    {
        INVARIANT(acpi.get_lapic_address() != nullptr && acpi.get_io_apic_address() != nullptr,
            "a parse that succeeds with no %s", acpi.get_lapic_address() ? "IO-APIC" : "local APIC");
        phys_of(acpi.get_lapic_address());
        phys_of(acpi.get_io_apic_address());
    }
    else
    {
        INVARIANT(acpi.get_lapic_address() == nullptr && acpi.get_io_apic_address() == nullptr,
            "an APIC's page kept by a parse that failed");
    }
    INVARIANT(held == (err.ok() ? 2u : 0u), "%zu slots of the window held after the parse, where %u are the APICs'",
        held, err.ok() ? 2u : 0u);

    if (faulty)
    {
        fuzz::reached(refused ? "the window refused" : "a window that had room after all");
        return;
    }

    INVARIANT(err.ok() == e.ok, "the parse says %s where the machine is %s", err.ok() ? "yes" : "no",
        e.ok ? "whole" : "not one to boot");
    check_numa(e);
    if (!e.ok)
    {
        fuzz::reached("no machine");
        return;
    }

    INVARIANT(phys_of(acpi.get_lapic_address()) == e.lapic, "the local APIC mapped at 0x%llx, not 0x%llx",
        (ull)phys_of(acpi.get_lapic_address()), (ull)e.lapic);
    INVARIANT(phys_of(acpi.get_io_apic_address()) == e.io_apic, "the IO-APIC mapped at 0x%llx, where the one to "
        "drive is at 0x%llx", (ull)phys_of(acpi.get_io_apic_address()), (ull)e.io_apic);
    for (ulong cpu = 0; cpu < e.cpus.size(); cpu++)
    {
        INVARIANT(ApicMap::id(cpu) == e.cpus[cpu] && ApicMap::index(e.cpus[cpu]) == cpu,
            "CPU %lu must map to APIC %lu in both directions", cpu, e.cpus[cpu]);
        INVARIANT(cpu < kernel::inserted.size() && kernel::inserted[cpu] == cpu, "missing CPU %lu", cpu);
    }
    INVARIANT(kernel::inserted.size() == e.cpus.size(), "%zu CPUs taken, where the MADT enables %zu", kernel::inserted.size(),
        e.cpus.size());
    for (u32 irq = 0; irq < 256; irq++)
    {
        u32 gsi = irq;
        u16 flags = 0;
        for (auto& o : e.overrides)
        {
            if (o.irq == irq)
            {
                gsi = o.gsi;
                flags = o.flags;
                break;
            }
        }
        const u8 i = static_cast<u8>(irq);
        INVARIANT(acpi.get_gsi_by_irq(i) == gsi && acpi.get_irq_flags(i) == flags,
            "irq %u goes to gsi %u flags 0x%x, not %u 0x%x", irq, acpi.get_gsi_by_irq(i), acpi.get_irq_flags(i), gsi, flags);
    }
    INVARIANT(acpi.get_pm1a_cnt_port() == e.pm1a, "PM1a at 0x%lx, not 0x%lx", acpi.get_pm1a_cnt_port(), e.pm1a);
    INVARIANT(acpi.get_pm1b_cnt_port() == e.pm1b, "PM1b at 0x%lx, not 0x%lx", acpi.get_pm1b_cnt_port(), e.pm1b);
    u8 typ_a = 0xFF, typ_b = 0xFF;
    const bool s5 = acpi.get_s5(typ_a, typ_b);
    INVARIANT(s5 == e.s5, "a \\_S5 %s", e.s5 ? "missed" : "from nowhere");
    INVARIANT(!s5 || (typ_a == e.s5_a && typ_b == e.s5_b), "the \\_S5 read as %u and %u, where the DSDT's is "
        "%u and %u", typ_a, typ_b, e.s5_a, e.s5_b);
    INVARIANT(acpi.has_reset_reg() == e.reset && acpi.get_reset_reg_port() == e.reset_port &&
        acpi.get_reset_value() == e.reset_value, "the reset register is not the FADT's");
    INVARIANT(acpi.get_century_register() == e.century, "the century register is %u, not %u",
        acpi.get_century_register(), e.century);
    INVARIANT(acpi.get_hpet_base_phys() == e.hpet_base && acpi.get_hpet_min_tick() == e.hpet_tick,
        "the HPET at 0x%lx tick %u, not 0x%lx %u", acpi.get_hpet_base_phys(), acpi.get_hpet_min_tick(), e.hpet_base,
        e.hpet_tick);
    INVARIANT(acpi.has_firmware_watchdog() == e.wdat, "a firmware watchdog %s", e.wdat ? "missed" : "from nowhere");

    INVARIANT(acpi.has_dmar() == e.dmar, "a DMAR %s", e.dmar ? "missed" : "from nowhere");
    INVARIANT(acpi.dmar_complete() == (e.dmar && e.dmar_whole), "the DMAR said %s, where it is %s",
        acpi.dmar_complete() ? "whole" : "not whole", (e.dmar && e.dmar_whole) ? "whole" : "not");
    if (e.dmar)
    {
        INVARIANT(acpi.get_dmar_width() == e.dmar_width && acpi.get_dmar_flags() == e.dmar_flags,
            "the DMAR's width %u flags 0x%x, not %u 0x%x", acpi.get_dmar_width(), acpi.get_dmar_flags(), e.dmar_width,
            e.dmar_flags);
        INVARIANT(acpi.get_dmar_unit_count() == e.units.size() && acpi.get_dmar_reserved_count() == e.regions.size(),
            "%zu units and %zu regions kept, where the DMAR has %zu and %zu", acpi.get_dmar_unit_count(),
            acpi.get_dmar_reserved_count(), e.units.size(), e.regions.size());
        for (size_t i = 0; i < e.units.size(); i++)
        {
            const Acpi::DmarUnit* u = acpi.get_dmar_unit(i);
            const Unit& x = e.units[i];
            INVARIANT(u != nullptr && u->base == x.base && u->segment == x.segment && u->include_all == x.all &&
                u->size == x.size && same_scopes(u->scope, u->scope_count, x.scopes), "unit %zu not the DMAR's", i);
        }
        for (size_t i = 0; i < e.regions.size(); i++)
        {
            const Acpi::DmarReserved* r = acpi.get_dmar_reserved(i);
            const Region& x = e.regions[i];
            INVARIANT(r != nullptr && r->base == x.base && r->limit == x.limit && r->segment == x.segment &&
                same_scopes(r->scope, r->scope_count, x.scopes), "reserved region %zu not the DMAR's", i);
        }
        INVARIANT(acpi.get_dmar_unit(e.units.size()) == nullptr && acpi.get_dmar_reserved(e.regions.size()) == nullptr,
            "a unit or a region past the count");
        if (e.dmar_whole && e.units.size() >= 2)
            fuzz::reached("a DMAR of two units, whole");
        if (!e.dmar_whole)
            fuzz::reached("a DMAR not kept whole");
    }
    INVARIANT(acpi.get_mcfg_base() == e.mcfg_base && acpi.get_mcfg_start_bus() == e.mcfg_start &&
        acpi.get_mcfg_end_bus() == e.mcfg_end, "ECAM at 0x%lx buses %u-%u, not 0x%llx %u-%u", acpi.get_mcfg_base(),
        acpi.get_mcfg_start_bus(), acpi.get_mcfg_end_bus(), (ull)e.mcfg_base, e.mcfg_start, e.mcfg_end);
    if (e.mcfg_base != 0)
        fuzz::reached("an ECAM window");

    fuzz::reached("a machine");
    if (e.cpus.size() > 1)
        fuzz::reached("a machine of several CPUs");
    if (e.reset && e.wdat && e.hpet_base != 0)
        fuzz::reached("a machine with every table read");
    if (tables.size() > 20)
        fuzz::reached("a firmware of many tables");
}

void reset()
{
    while (!maps.empty())
        release(maps.begin());
    held = 0;
    window = WINDOW_SLOTS;
    fail_at = -1;
    map_calls = 0;
    refused = false;
    phys.clear();
    kernel::inserted.clear();
    kernel::grub::rsdp.clear();
    auto& acpi = Acpi::get_instance();
    acpi.~Acpi();
    new (&acpi) Acpi();
    auto& numa = Numa::get_instance();
    numa.~Numa();
    new (&numa) Numa();
}

}

const fuzz::Target fuzz::THE_TARGET = {"acpi", reset, run, 4096, 20000};
