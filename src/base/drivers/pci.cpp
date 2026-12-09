#include "pci.h"

#include <kernel/klog.h>
#include <kernel/parameters.h>
#include <hal/pci.h>
#include <kernel/raw_spin_lock.h>

Pci::Pci()
    : device_count_(0)
    , extended_buses_(0)
{
    klog(0, "Pci 0x%p", this);
}

Pci::~Pci()
{
}

const char* Pci::class_to_str(u16 cls)
{
    switch (cls)
    {
    case CLS_UNCLASSIFIED:
        return "Unclassified";
    case CLS_MASS_STORAGE_CONTROLLER:
        return "Storage";
    case CLS_NETWORK_CONTROLLER:
        return "Network";
    case CLS_DISPLAY_CONTROLLER:
        return "Display";
    case CLS_MULTIMEDIA_CONTROLLER:
        return "Multimedia";
    case CLS_MEMORY_CONTROLLER:
        return "Memory";
    case CLS_BRIDGE_DEVICE:
        return "Bridge";
    case CLS_SIMPLE_COMM:
        return "Comm";
    case CLS_BASE_SYSTEM_PERIPHERAL:
        return "System";
    case CLS_INPUT_DEVICE:
        return "Input";
    case CLS_DOCKING_STATION:
        return "Dock";
    case CLS_PROCESSOR:
        return "Processor";
    case CLS_SERIAL_BUS:
        return "SerialBus";
    case CLS_WIRELESS:
        return "Wireless";
    case CLS_INTELLIGENT_IO:
        return "I2O";
    case CLS_SATELLITE_COMM:
        return "Satellite";
    case CLS_ENCRYPTION:
        return "Crypto";
    case CLS_SIGNAL_PROCESSING:
        return "DSP";
    default:
        return "Unknown";
    }
}

const char* Pci::sub_class_to_str(u16 cls, u16 subcls)
{
    switch (cls)
    {
    case CLS_UNCLASSIFIED:
        return "Unknown";
    case CLS_MASS_STORAGE_CONTROLLER:
        switch (subcls)
        {
        case SUB_CLS_SCSI_BUS_CONTROLLER:
            return "SCSI";
        case SUB_CLS_IDE_CONTROLLER:
            return "IDE";
        case SUB_CLS_SATA:
            return "SATA";
        case SUB_CLS_NV_ME:
            return "NVMe";
        default:
            return "Unknown";
        }
    case CLS_NETWORK_CONTROLLER:
        switch (subcls)
        {
        case SUB_CLS_ETHERNET_CONTROLLER:
            return "Ethernet";
        default:
            return "Unknown";
        }
    case CLS_DISPLAY_CONTROLLER:
        switch (subcls)
        {
        case SUB_CLS_VGA_COMPATIBLE_CONTROLLER:
            return "VGA";
        default:
            return "Unknown";
        }
    case CLS_MULTIMEDIA_CONTROLLER:
        return "Unknown";
    case CLS_MEMORY_CONTROLLER:
        switch (subcls)
        {
        case 0x0:
            return "RAM";
        case 0x1:
            return "Flash";
        default:
            return "Unknown";
        }
    case CLS_BRIDGE_DEVICE:
        switch (subcls)
        {
        case SUB_CLS_HOST_BRIDGE:
            return "Host";
        case SUB_CLS_ISA_BRIDGE:
            return "ISA";
        case 0x2:
            return "EISA";
        case 0x3:
            return "MCA";
        case SUB_CLS_PCI_BRIDGE:
            return "PCI";
        case 0x5:
            return "PCMCIA";
        case SUB_CLS_OTHER_BRIDGE:
            return "Other";
        default:
            return "Unknown";
        }
    case CLS_SIMPLE_COMM:
        switch (subcls)
        {
        case 0x0:
            return "Serial";
        case 0x1:
            return "Parallel";
        default:
            return "Unknown";
        }
    case CLS_BASE_SYSTEM_PERIPHERAL:
        switch (subcls)
        {
        case 0x0:
            return "PIC";
        case 0x1:
            return "DMA";
        case 0x2:
            return "Timer";
        case 0x3:
            return "RTC";
        case 0x80:
            return "Other";
        default:
            return "Unknown";
        }
    case CLS_INPUT_DEVICE:
        switch (subcls)
        {
        case 0x0:
            return "Keyboard";
        case 0x1:
            return "Pen";
        case 0x2:
            return "Mouse";
        case 0x3:
            return "Scanner";
        case 0x4:
            return "Gameport";
        case 0x80:
            return "Other";
        default:
            return "Unknown";
        }
    case CLS_SERIAL_BUS:
        switch (subcls)
        {
        case SUB_CLS_FIRE_WIRE:
            return "FireWire";
        case SUB_CLS_USB:
            return "USB";
        case SUB_CLS_SM_BUS:
            return "SMBus";
        case 0x80:
            return "Other";
        default:
            return "Unknown";
        }
    default:
        return "Unknown";
    }
}

const char* Pci::vendor_to_str(u16 vendor)
{
    switch (vendor)
    {
    case VENDOR_INTEL:
        return "Intel";
    case VENDOR_BOCHS:
        return "Bochs";
    case VENDOR_VIRTIO:
        return "Virtio";
    case VENDOR_RED_HAT:
        return "RedHat";
    case VENDOR_AMD:
        return "AMD";
    case VENDOR_REALTEK:
        return "Realtek";
    default:
        return "Unknown";
    }
}

const char* Pci::device_to_str(u16 vendor, u16 dev)
{
    switch (vendor)
    {
    case VENDOR_INTEL:
        switch (dev)
        {
        case 0x29C0:
            return "82G33 MCH";
        case 0x2918:
            return "ICH9 LPC";
        case 0x2930:
            return "ICH9 SMBus";
        default:
            return "Unknown";
        }
    case VENDOR_BOCHS:
        switch (dev)
        {
        case 0x1111:
            return "VGA";
        default:
            return "Unknown";
        }
    case VENDOR_VIRTIO:
        switch (dev)
        {
        case DEV_VIRTIO_BLK:
            return "Blk";
        case DEV_VIRTIO_BALLOON:
            return "Balloon";
        case DEV_VIRTIO_CONSOLE:
            return "Console";
        case DEV_VIRTIO_RNG:
            return "Rng";
        case DEV_VIRTIO_NETWORK:
            return "Network";
        case DEV_VIRTIO_SCSI:
            return "Scsi";
        case DEV_VIRTIO_GPU:
            return "Gpu";
        case DEV_VIRTIO_INPUT:
            return "Input";
        case DEV_VIRTIO_SOCKET:
            return "Socket";
        case DEV_VIRTIO_NET_MODERN:
            return "Network";
        case DEV_VIRTIO_BLK_MODERN:
            return "Blk";
        default:
            return "Unknown";
        }
    case VENDOR_RED_HAT:
        switch (dev)
        {
        case DEV_RED_HAT_PCIE_BRIDGE:
            return "PCIe Bridge";
        case 0x000D:
            return "XHCI USB";
        case 0x0010:
            return "QXL GPU";
        case 0x0100:
            return "QXL VGA";
        default:
            return "Unknown";
        }
    default:
        return "Unknown";
    }
}

namespace {

/* Serializes config access. Config access is BSP-serialized at boot, but
   the surface is exported to Rust drivers that run post-SMP, where two CPUs
   could otherwise interleave a read-modify-write. The RMW helpers (word/byte
   writes) hold the lock across the whole read-modify-write. The raw dword
   accessors are the arch backend (x86: port CAM; arm64: ECAM).

   A function-local static, not a global: its constructor registers it with
   the watchdog, and a global's constructor is one this kernel never runs --
   as a global it went unwatched from the day it was written. */
kernel::RawSpinLock& config_lock()
{
    static kernel::RawSpinLock lock;
    return lock;
}

u32 config_read_dword_raw(u16 bus, u16 slot, u16 func, u16 offset)
{
    return hal::pci_config_read32(bus, slot, func, offset);
}

void config_write_dword_raw(u16 bus, u16 slot, u16 func, u16 offset, u32 value)
{
    hal::pci_config_write32(bus, slot, func, offset, value);
}

}

u16 Pci::read_word(u16 bus, u16 slot, u16 func, u16 offset)
{
    ulong flags = config_lock().lock_irq_save();
    u32 dword = config_read_dword_raw(bus, slot, func, offset);
    config_lock().unlock_irq_restore(flags);
    return (u16)((dword >> ((offset & 2) * 8)) & 0xffff);
}

u32 Pci::read_dword(u16 bus, u16 slot, u16 func, u16 offset)
{
    ulong flags = config_lock().lock_irq_save();
    u32 dword = config_read_dword_raw(bus, slot, func, offset);
    config_lock().unlock_irq_restore(flags);
    return dword;
}

void Pci::write_dword(u16 bus, u16 slot, u16 func, u16 offset, u32 value)
{
    ulong flags = config_lock().lock_irq_save();
    config_write_dword_raw(bus, slot, func, offset, value);
    config_lock().unlock_irq_restore(flags);
}

void Pci::write_word(u16 bus, u16 slot, u16 func, u16 offset, u16 value)
{
    ulong flags = config_lock().lock_irq_save();
    hal::pci_config_write16(bus, slot, func, offset, value);
    config_lock().unlock_irq_restore(flags);
}

u8 Pci::read_byte(u16 bus, u16 slot, u16 func, u16 offset)
{
    u32 dword = read_dword(bus, slot, func, offset);
    return (u8)((dword >> ((offset & 3) * 8)) & 0xFF);
}

void Pci::write_byte(u16 bus, u16 slot, u16 func, u16 offset, u8 value)
{
    ulong flags = config_lock().lock_irq_save();
    hal::pci_config_write8(bus, slot, func, offset, value);
    config_lock().unlock_irq_restore(flags);
}

u8 Pci::find_capability(u16 bus, u16 slot, u16 func, u8 cap_id, u8 start_offset)
{
    /* Check status register bit 4 (Capabilities List) */
    u16 status = read_word(bus, slot, func, 0x06);
    if (!(status & (1 << 4)))
        return 0;

    u8 offset;
    if (start_offset != 0)
    {
        /* Resume from a previous capability's next pointer */
        offset = read_byte(bus, slot, func, start_offset + 1) & 0xFC;
    }
    else
    {
        /* Start from the capabilities pointer at offset 0x34 */
        offset = read_byte(bus, slot, func, 0x34) & 0xFC;
    }

    for (int i = 0; i < 48 && offset != 0; i++)
    {
        u8 id = read_byte(bus, slot, func, offset);
        if (id == cap_id)
            return offset;
        offset = read_byte(bus, slot, func, offset + 1) & 0xFC;
    }

    return 0;
}

u32 Pci::get_bar(u16 bus, u16 slot, u16 func, u8 bar)
{
    return read_dword(bus, slot, func, 0x10 + bar * 4);
}

bool Pci::probe_mmio_bar(const DeviceInfo& dev, u8 bar, ulong& base, ulong& size)
{
    static constexpr u16 COMMAND = 0x04;
    static constexpr u16 MEM_DECODE = 1u << 1;
    static constexpr u16 BAR_BASE = 0x10;
    static constexpr u16 HEADER = 0x0c;
    static constexpr u8 ENDPOINT_BARS = 6;
    static constexpr u8 BRIDGE_BARS = 2;
    if (bar >= ENDPOINT_BARS)
        return false;

    const ulong flags = config_lock().lock_irq_save();
    const u32 header = (config_read_dword_raw(dev.bus, dev.slot, dev.func, HEADER) >> 16) & 0x7fu;
    const u8 count = header == 0 ? ENDPOINT_BARS : header == 1 ? BRIDGE_BARS : 0;
    if (bar >= count)
    {
        config_lock().unlock_irq_restore(flags);
        return false;
    }

    /* A BIR must name the first dword of a BAR. The upper half of a 64-bit
       BAR has no type bits of its own. */
    u8 index = 0;
    while (index < bar)
    {
        const u32 value = config_read_dword_raw(dev.bus, dev.slot, dev.func, BAR_BASE + index * sizeof(u32));
        index += (value & 0x7u) == 0x4u ? 2 : 1;
    }
    const u16 reg = BAR_BASE + bar * sizeof(u32);
    const u32 low = config_read_dword_raw(dev.bus, dev.slot, dev.func, reg);
    const bool wide = (low & 0x6u) == 0x4u;
    if (index != bar || (low & 1u) || (low & 0x6u) == 0x6u || (wide && bar == count - 1))
    {
        config_lock().unlock_irq_restore(flags);
        return false;
    }

    const u32 high = wide ? config_read_dword_raw(dev.bus, dev.slot, dev.func, reg + 4) : 0;
    base = (static_cast<ulong>(high) << 32) | (low & ~0xFu);
    if (base == 0)
    {
        config_lock().unlock_irq_restore(flags);
        return false;
    }

    const u16 command = static_cast<u16>(config_read_dword_raw(dev.bus, dev.slot, dev.func, COMMAND));
    hal::pci_config_write16(dev.bus, dev.slot, dev.func, COMMAND, command & ~MEM_DECODE);
    config_write_dword_raw(dev.bus, dev.slot, dev.func, reg, ~0u);
    if (wide)
        config_write_dword_raw(dev.bus, dev.slot, dev.func, reg + 4, ~0u);
    const u32 low_mask = config_read_dword_raw(dev.bus, dev.slot, dev.func, reg);
    const u32 high_mask = wide ? config_read_dword_raw(dev.bus, dev.slot, dev.func, reg + 4) : ~0u;
    if (wide)
        config_write_dword_raw(dev.bus, dev.slot, dev.func, reg + 4, high);
    config_write_dword_raw(dev.bus, dev.slot, dev.func, reg, low);
    hal::pci_config_write16(dev.bus, dev.slot, dev.func, COMMAND, command);
    config_lock().unlock_irq_restore(flags);

    size = ~((static_cast<ulong>(high_mask) << 32) | (low_mask & ~0xFu)) + 1;
    return size != 0 && (size & (size - 1)) == 0;
}

u8 Pci::get_interrupt_line(u16 bus, u16 slot, u16 func)
{
    return read_word(bus, slot, func, 0x3C) & 0xFF;
}

u8 Pci::get_interrupt_pin(u16 bus, u16 slot, u16 func)
{
    return (read_word(bus, slot, func, 0x3C) >> 8) & 0xFF;
}

void Pci::enable_bus_mastering(u16 bus, u16 slot, u16 func)
{
    take(bus, slot, func);
    u16 cmd = read_word(bus, slot, func, 0x04);
    cmd |= (1 << 2); /* Bus Master Enable */
    write_word(bus, slot, func, 0x04, cmd);
}

u16 Pci::find_extended_capability(u16 bus, u16 slot, u16 func, u16 cap_id)
{
    /* The list (PCIe 5.0, 7.6.2): a header a capability -- its id (15:0),
       version (19:16) and the next one's offset (31:20) -- from 0x100; a
       walk no longer than the space has dwords for */
    static const u16 EXTENDED_FIRST = 0x100;
    static const u16 EXTENDED_END = 0x1000;
    static const ulong WALK_MAX = (EXTENDED_END - EXTENDED_FIRST) / 4;
    static const u32 NEXT_SHIFT = 20;
    static const u32 NEXT_MASK = 0xFFC;
    static const u32 ID_MASK = 0xFFFF;
    u16 at = EXTENDED_FIRST;
    for (ulong n = 0; n < WALK_MAX && at >= EXTENDED_FIRST && at <= EXTENDED_END - 4; n++)
    {
        const u32 head = read_dword(bus, slot, func, at);
        if (head == 0 || head == 0xFFFFFFFFU)
            return 0;
        if ((head & ID_MASK) == cap_id)
            return at;
        at = (u16)((head >> NEXT_SHIFT) & NEXT_MASK);
    }
    return 0;
}

Pci::DeviceInfo* Pci::find_by_bdf(u16 bus, u16 slot, u16 func)
{
    for (ulong i = 0; i < device_count_; i++)
    {
        auto& d = devices_[i];
        if (d.valid && d.bus == bus && d.slot == slot && d.func == func)
            return &d;
    }
    return nullptr;
}

void Pci::take(u16 bus, u16 slot, u16 func)
{
    auto* d = find_by_bdf(bus, slot, func);
    if (d != nullptr)
        __atomic_store_n(&d->driven, true, __ATOMIC_RELEASE);
}

bool Pci::is_driven(u16 bus, u16 slot, u16 func)
{
    auto* d = find_by_bdf(bus, slot, func);
    return d != nullptr && __atomic_load_n(&d->driven, __ATOMIC_ACQUIRE);
}

u16 Pci::get_vendor_id(u16 bus, u16 device, u16 function)
{
    return read_word(bus, device, function, 0);
}

u16 Pci::get_device_id(u16 bus, u16 device, u16 function)
{
    return read_word(bus, device, function, 0x2);
}

u8 Pci::get_class_id(u16 bus, u16 device, u16 function)
{
    u16 r0 = read_word(bus, device, function, 0xA);
    return (r0 & 0xFF00) >> 8;
}

u8 Pci::get_sub_class_id(u16 bus, u16 device, u16 function)
{
    u16 r0 = read_word(bus, device, function, 0xA);
    return (r0 & 0x00FF);
}

u8 Pci::get_prog_if(u16 bus, u16 device, u16 function)
{
    u16 r0 = read_word(bus, device, function, 0x8);
    return (r0 >> 8) & 0xFF;
}

u8 Pci::get_revision_id(u16 bus, u16 device, u16 function)
{
    u16 r0 = read_word(bus, device, function, 0x8);
    return (r0 & 0x00FF);
}

void Pci::scan()
{
    /* The header type's bit that says a device has functions past its
       first (PCI 3.0, 6.2.1) */
    static const u16 HEADER_TYPE = 0x0E;
    static const u8 HEADER_MULTI_FUNCTION = 0x80;

    ulong found = 0;

    device_count_ = 0;
	for(u32 bus = 0; bus < 256; bus++)
    {
        for(u32 slot = 0; slot < 32; slot++)
        {
            bool multi_function = false;

            for(u32 function = 0; function < 8; function++)
            {
                u16 vendor = get_vendor_id(bus, slot, function);
                if(vendor == 0xffff)
                {
                    /* No function 0, no device: the others are its */
                    if (function == 0)
                        break;
                    continue;
                }

                /* Functions past the first only where function 0 says there
                   are any. A device of one function need not decode the
                   function number at all, and answers for all eight: it was
                   listed eight times over, and a driver would have taken it
                   as many. */
                if (function == 0)
                    multi_function = (read_byte(bus, slot, 0, HEADER_TYPE) & HEADER_MULTI_FUNCTION) != 0;
                else if (!multi_function)
                    break;

                u16 device = get_device_id(bus, slot, function);
                u16 cls = get_class_id(bus, slot, function);
                u16 scls = get_sub_class_id(bus, slot, function);
                u16 prog_if = get_prog_if(bus, slot, function);
                u16 rev_id = get_revision_id(bus, slot, function);

                klog(0, "vnd %s(0x%lX) dev %s(0x%lX) %s(0x%lX) %s(0x%lX) p 0x%lX r 0x%lX",
                    vendor_to_str(vendor), (ulong)vendor, device_to_str(vendor, device), (ulong)device, class_to_str(cls), (ulong)cls, sub_class_to_str(cls, scls), (ulong)scls, (ulong)prog_if, (ulong)rev_id);

                found++;
                if (device_count_ < MAX_DEVICES)
                {
                    auto& d = devices_[device_count_];
                    d.bus = bus;
                    d.slot = slot;
                    d.func = function;
                    d.vendor = vendor;
                    d.device = device;
                    d.base_class = cls;
                    d.sub_class = scls;
                    d.prog_if = prog_if;
                    d.revision_id = rev_id;
                    d.interrupt_line = get_interrupt_line(bus, slot, function);
                    d.interrupt_pin = get_interrupt_pin(bus, slot, function);
                    d.valid = true;
                    d.kept = kernel::Parameters::get_instance().is_guest_pci((u16)bus, (u16)slot, (u16)function);
                    d.driven = false;
                    d.msi_claimed = false;
                    if (d.kept)
                        klog(0, "pci: %02lx:%02lx.%lx kept for guests (guestpci=): no driver of the host's takes it",
                            (ulong)bus, (ulong)slot, (ulong)function);
                    device_count_++;
                }
            }
        }
    }

    /* Each bus's extended space, checked on the first function found there:
       PCIe's capabilities past 256 bytes -- ACS, the Resizable BAR -- which
       hv reads of a function it gives a guest and of the bridges above it */
    extended_buses_ = 0;
    for (ulong i = 0; i < device_count_; i++)
    {
        const DeviceInfo& d = devices_[i];
        if (i > 0 && devices_[i - 1].bus == d.bus)
            continue;
        if (hal::pci_extended_open(d.bus, d.slot, d.func))
            extended_buses_++;
    }
    klog(0, "pci: %lu functions; the extended space of %lu of their buses reachable", device_count_, extended_buses_);

    /* Said: a device past the table is one no driver is shown */
    if (found > device_count_)
        klog(0, "pci: %lu devices, %lu of them in the table: the rest have no driver looking for them", found,
            device_count_);

    /* Firmware programs BARs on x86; bare -kernel arm64 must assign them. */
    hal::pci_assign_resources(devices_, device_count_, sizeof(DeviceInfo));
}

Pci::DeviceInfo* Pci::find_device(u16 vendor, u16 device, ulong start_index)
{
    for (ulong i = start_index; i < device_count_; i++)
    {
        if (devices_[i].valid && devices_[i].vendor == vendor && devices_[i].device == device)
            return &devices_[i];
    }
    return nullptr;
}

Pci::DeviceInfo* Pci::get_device(ulong index)
{
    if (index >= device_count_)
        return nullptr;
    return &devices_[index];
}

ulong Pci::get_device_count()
{
    return device_count_;
}

void Pci::dump(stdlib::Printer& printer)
{
    for (ulong i = 0; i < device_count_; i++)
    {
        auto& d = devices_[i];
        if (!d.valid)
            continue;

        printer.printf("%02lx:%02lx.%lx vnd %s(0x%lX) dev %s(0x%lX) %s(0x%lX) %s(0x%lX) p 0x%lX r 0x%lX%s\n",
            (ulong)d.bus, (ulong)d.slot, (ulong)d.func,
            vendor_to_str(d.vendor), (ulong)d.vendor, device_to_str(d.vendor, d.device), (ulong)d.device, class_to_str(d.base_class), (ulong)d.base_class, sub_class_to_str(d.base_class, d.sub_class), (ulong)d.sub_class, (ulong)d.prog_if, (ulong)d.revision_id,
            d.kept ? " kept for guests" : (__atomic_load_n(&d.driven, __ATOMIC_ACQUIRE) ? " a driver's" : ""));
    }
}