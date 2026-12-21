use ffi::pci;

pub mod proximity;

/// Follow the configured secondary bus numbers to the root. A root
/// port's _ADR can be more specific than the host bridge's _PXM.
pub fn root_port(dev: PciDevice) -> Option<(u8, u32)> {
    let mut bus = u8::try_from(dev.bus).ok()?;
    let mut adr = u32::from(dev.slot) << 16 | u32::from(dev.func);
    let mut seen = [false; 256];
    loop {
        if core::mem::replace(&mut seen[usize::from(bus)], true) { return None; }
        let mut parent = None;
        for i in 0..device_count() {
            let Some(d) = get_device(i) else { continue };
            if (d.class, d.subclass) != (6, 4) { continue; }
            let [primary, secondary, last, _] = d.read_config32(0x18).to_le_bytes();
            if secondary != bus || secondary == 0 || last < bus { continue; }
            if u16::from(primary) != d.bus || parent.is_some() { return None; }
            parent = Some((primary, u32::from(d.slot) << 16 | u32::from(d.func)));
        }
        let Some(next) = parent else { return Some((bus, adr)); };
        (bus, adr) = next;
    }
}

/// What the kernel is handed to fill in: zeroes, which no device is.
const NO_DEVICE: pci::PciDeviceInfo = pci::PciDeviceInfo {
    bus: 0, slot: 0, func: 0, vendor: 0, device: 0,
    cls: 0, subclass: 0, prog_if: 0, revision: 0, irq_line: 0, irq_pin: 0,
};

/// The base address registers a function has, and what a BAR's low bits
/// say: an I/O space BAR, a memory BAR's type (a 64-bit one is a pair), and
/// the flag bits under a memory BAR's address.
const BARS: u8 = 6;
const BAR_IO: u32 = 1;
const BAR_TYPE_MASK: u32 = 0x6;
const BAR_TYPE_64: u32 = 0x4;
const BAR_FLAGS: u32 = 0xF;

#[derive(Clone, Copy, Debug)]
pub struct PciDevice {
    pub bus: u16,
    pub slot: u16,
    pub func: u16,
    pub vendor: u16,
    pub device: u16,
    pub class: u8,
    pub subclass: u8,
    pub prog_if: u8,
    pub revision: u8,
    pub irq_line: u8,
    pub irq_pin: u8,
}

impl PciDevice {
    fn from_ffi(info: &pci::PciDeviceInfo) -> Self {
        Self {
            bus: info.bus,
            slot: info.slot,
            func: info.func,
            vendor: info.vendor,
            device: info.device,
            class: info.cls,
            subclass: info.subclass,
            prog_if: info.prog_if,
            revision: info.revision,
            irq_line: info.irq_line,
            irq_pin: info.irq_pin,
        }
    }

    pub fn read_config8(&self, offset: u16) -> u8 {
        unsafe { pci::kernel_pci_read_config8(self.bus, self.slot, self.func, offset) }
    }

    pub fn read_config16(&self, offset: u16) -> u16 {
        unsafe { pci::kernel_pci_read_config16(self.bus, self.slot, self.func, offset) }
    }

    pub fn read_config32(&self, offset: u16) -> u32 {
        unsafe { pci::kernel_pci_read_config32(self.bus, self.slot, self.func, offset) }
    }

    pub fn write_config8(&self, offset: u16, val: u8) {
        unsafe { pci::kernel_pci_write_config8(self.bus, self.slot, self.func, offset, val) }
    }

    pub fn write_config16(&self, offset: u16, val: u16) {
        unsafe { pci::kernel_pci_write_config16(self.bus, self.slot, self.func, offset, val) }
    }

    pub fn write_config32(&self, offset: u16, val: u32) {
        unsafe { pci::kernel_pci_write_config32(self.bus, self.slot, self.func, offset, val) }
    }

    /// BAR `bar`'s raw word: 0 for an index past the six a function has --
    /// whose config offset would be another register's.
    pub fn get_bar(&self, bar: u8) -> u32 {
        if bar >= BARS {
            return 0;
        }
        unsafe { pci::kernel_pci_get_bar(self.bus, self.slot, self.func, bar) }
    }

    /// The address memory BAR `bar` maps, read as its type bits say: the
    /// pair `bar`, `bar + 1` for a 64-bit one -- any index, not only an
    /// even one -- and `bar` alone for a 32-bit one; 0 for an I/O BAR, for
    /// an index past the six or a pair that would run past them, or for
    /// one nothing assigned. The high half was once ORed in from the next
    /// BAR whatever the type, which for a 32-bit BAR is another's.
    pub fn bar_address(&self, bar: u8) -> u64 {
        let low = self.get_bar(bar);
        if bar >= BARS || low & BAR_IO != 0 {
            return 0;
        }
        let base = u64::from(low & !BAR_FLAGS);
        if low & BAR_TYPE_MASK != BAR_TYPE_64 {
            return base;
        }
        if bar + 1 >= BARS {
            return 0;
        }
        (u64::from(self.get_bar(bar + 1)) << 32) | base
    }

    /// Bus mastering on, for a driver of the host's: the function taken by
    /// it too (`take`).
    pub fn enable_bus_mastering(&self) {
        unsafe { pci::kernel_pci_enable_bus_mastering(self.bus, self.slot, self.func) }
    }

    /// The function a driver of the host's: given to no guest from here on.
    /// What a driver that turns on no bus mastering says at its probe -- the
    /// one that does says it with that.
    pub fn take(&self) {
        pci::kernel_pci_take(self.bus, self.slot, self.func)
    }

    /// Whether a driver of the host's has taken it.
    pub fn driven(&self) -> bool {
        pci::kernel_pci_driven(self.bus, self.slot, self.func) != 0
    }

    /// Whether it is kept for guests (`guestpci=`): no driver of the host's
    /// is shown it.
    pub fn kept(&self) -> bool {
        pci::kernel_pci_kept(self.bus, self.slot, self.func) != 0
    }

    pub fn find_capability(&self, cap_id: u8) -> Option<u8> {
        let off = unsafe {
            pci::kernel_pci_find_capability(self.bus, self.slot, self.func, cap_id, 0)
        };
        if off == 0 { None } else { Some(off) }
    }

    /// The extended capability (PCIe's, past 256 bytes) of id `cap_id`: its
    /// offset, None where the function has none -- or its bus has no
    /// extended space reachable (x86-64: no MCFG, or its window refused).
    pub fn find_extended_capability(&self, cap_id: u16) -> Option<u16> {
        let off = unsafe {
            pci::kernel_pci_find_extended_capability(self.bus, self.slot, self.func, cap_id)
        };
        if off == 0 { None } else { Some(off) }
    }

    pub fn find_capability_from(&self, cap_id: u8, start_offset: u8) -> Option<u8> {
        let off = unsafe {
            pci::kernel_pci_find_capability(
                self.bus, self.slot, self.func, cap_id, start_offset)
        };
        if off == 0 { None } else { Some(off) }
    }
}

pub fn find_device(vendor: u16, device: u16) -> Option<PciDevice> {
    find_device_from(vendor, device, 0).map(|(_, d)| d)
}

pub fn find_device_from(vendor: u16, device: u16, start: usize)
    -> Option<(usize, PciDevice)>
{
    let mut info = NO_DEVICE;
    let idx = unsafe {
        pci::kernel_pci_find_device(vendor, device, start, &mut info)
    };
    if idx >= 0 {
        Some((idx as usize, PciDevice::from_ffi(&info)))
    } else {
        None
    }
}

/// Look up a PCI device by bus/slot/func -- one kept for guests too, which
/// a driver's lookups pass over. Returns None if not found or vendor is
/// 0xFFFF.
pub fn get_device_by_bdf(bus: u16, slot: u16, func: u16) -> Option<PciDevice> {
    let vendor = unsafe {
        pci::kernel_pci_read_config16(bus, slot, func, 0x00)
    };
    if vendor == 0xFFFF || vendor == 0 {
        return None;
    }
    let device = unsafe {
        pci::kernel_pci_read_config16(bus, slot, func, 0x02)
    };
    /* The remaining fields from the scan's table */
    let mut info = NO_DEVICE;
    if unsafe { pci::kernel_pci_device_at(bus, slot, func, &mut info) } != 0 {
        return Some(PciDevice::from_ffi(&info));
    }
    /* Device not in scan list -- build a minimal descriptor */
    Some(PciDevice {
        bus, slot, func,
        vendor,
        device,
        class: 0, subclass: 0, prog_if: 0, revision: 0,
        irq_line: 0, irq_pin: 0,
    })
}

pub fn device_count() -> usize {
    pci::kernel_pci_device_count()
}

/// The `index`-th function the scan found, one kept for guests too --
/// which `get_device` passes over: what the whole bus is, as IOMMU groups
/// are made of it.
pub fn get_any(index: usize) -> Option<PciDevice> {
    let mut info = NO_DEVICE;
    // SAFETY: `info` is a local, writable for the call.
    (unsafe { pci::kernel_pci_get_any(index, &mut info) } != 0).then(|| PciDevice::from_ffi(&info))
}

pub fn get_device(index: usize) -> Option<PciDevice> {
    let mut info = NO_DEVICE;
    let ok = unsafe { pci::kernel_pci_get_device(index, &mut info) };
    if ok != 0 {
        Some(PciDevice::from_ffi(&info))
    } else {
        None
    }
}

/// The screen's drawing held for as long as this lives: around a function's
/// BARs sized with its decoding off -- the firmware's framebuffer may be in
/// one of them, the boot GPU's, which does not answer meanwhile -- until
/// `release_screen` has said whether it is.
pub struct ScreenHold(());

impl ScreenHold {
    pub fn new() -> Self {
        pci::kernel_screen_hold(1);
        Self(())
    }
}

impl Drop for ScreenHold {
    fn drop(&mut self) {
        pci::kernel_screen_hold(0);
    }
}

/// The screen's framebuffer let go of for good, should it lie in
/// `[base, base + size)` -- a BAR of a function about to be given to a
/// guest: the kernel draws nothing there from then on, the panic's report
/// included. Whether it did.
pub fn release_screen(base: u64, size: u64) -> bool {
    pci::kernel_screen_release(base, size) != 0
}

pub mod vendor {
    pub const INTEL: u16 = 0x8086;
    pub const VIRTIO: u16 = 0x1AF4;
    pub const BOCHS: u16 = 0x1234;
    pub const RED_HAT: u16 = 0x1B36;
}

pub mod device {
    pub const VIRTIO_NET: u16 = 0x1000;
    pub const VIRTIO_BLK: u16 = 0x1001;
    pub const VIRTIO_CONSOLE: u16 = 0x1003;
    pub const VIRTIO_SCSI: u16 = 0x1004;
    pub const VIRTIO_RNG: u16 = 0x1005;
    pub const VIRTIO_NET_MODERN: u16 = 0x1041;
    pub const VIRTIO_BLK_MODERN: u16 = 0x1042;
    pub const VIRTIO_RNG_MODERN: u16 = 0x1044;
    pub const VIRTIO_SCSI_MODERN: u16 = 0x1048;
}
