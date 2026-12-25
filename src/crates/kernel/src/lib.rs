#![no_std]
#![feature(alloc_error_handler)]

extern crate alloc;

#[cfg(target_arch = "x86_64")]
mod bootctl;
mod crc32;
mod deadman;
mod frames;
mod memsites;
mod one_event;
mod ring;
mod seed;
mod sha256;
mod system;
mod trace;

use ffi::alloc::KernelAllocator;

#[global_allocator]
static ALLOCATOR: KernelAllocator = KernelAllocator;

/// Dispatch with an output callback on the calling task. The worker's
/// entry must live in the kernel even when a module calls this during unload.
///
/// # Safety
/// The line, sink and context are borrowed until the command returns.
#[no_mangle]
pub unsafe extern "C" fn kernel_cmd_dispatch(
    line: *const u8, len: usize, sink: ffi::cmd::CmdSink, ctx: *mut core::ffi::c_void,
) -> u32 {
    struct Sink(ffi::cmd::CmdSink, *mut core::ffi::c_void);
    impl kcore::cmd::Session for Sink {
        fn write(&mut self, data: &[u8]) {
            // SAFETY: the caller lent this callback for the duration of dispatch.
            unsafe { (self.0)(self.1, data.as_ptr(), data.len()) }
        }

        fn read(&mut self, _: &mut [u8], _: u64) -> Option<usize> { None }
    }

    // SAFETY: the caller provides len readable bytes.
    let bytes = unsafe { core::slice::from_raw_parts(line, len) };
    match core::str::from_utf8(bytes) {
        Ok(text) => kcore::cmd::dispatch_session(text, &mut Sink(sink, ctx)),
        Err(_) => 2,
    }
}

/// Dispatch console and boot-script lines through the same task and
/// channels as commands from Rust callers.
///
/// # Safety
/// The shell lends the line and the printer until this call returns.
/// Only the calling task touches either object.
#[no_mangle]
pub unsafe extern "C" fn rust_cmd_dispatch(line: *const u8, len: usize, printer: *mut core::ffi::c_void) -> u32 {
    // SAFETY: the C++ caller measured the live command line.
    let bytes = unsafe { core::slice::from_raw_parts(line, len) };
    // SAFETY: dispatch joins before the caller can release its printer.
    let mut out = unsafe { kcore::cmd::Output::from_raw(printer) };
    match core::str::from_utf8(bytes) {
        Ok(text) => kcore::cmd::dispatch_session(text, &mut out),
        Err(_) => {
            out.write_bytes(b"cmd: invalid UTF-8\n");
            2
        }
    }
}

/// Bind the booted release before the boot scripts can open a module.
///
/// # Safety
/// `printer` is the boot console's stdlib::Printer*, valid for this call.
#[no_mangle]
pub unsafe extern "C" fn rust_mount_root_fs(printer: *mut core::ffi::c_void) {
    let mut out = unsafe { kcore::cmd::Output::from_raw(printer) };
    fs::rootfs::mount_root_fs(&mut out);
    #[cfg(target_arch = "x86_64")]
    bootctl::mounted();
}

#[panic_handler]
fn panic(info: &core::panic::PanicInfo) -> ! {
    ffi::panic::panic_handler(info)
}

#[alloc_error_handler]
fn alloc_error(layout: core::alloc::Layout) -> ! {
    ffi::panic::alloc_error(layout)
}

/// Called once on each CPU before publishing it. Low word for SMT,
/// high word for L3, both in bits of the hardware ID.
#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub extern "C" fn rust_cpu_sharing() -> u64 {
    use kcore::cpu::x86::{cache_shifts, smt_shift};
    u64::from(smt_shift()) | (u64::from(cache_shifts().0) << 32)
}

#[no_mangle]
pub extern "C" fn rust_init() {
    hello::hello();
    /* The boot's deadline, deadman=N, first: it is there for a boot that
       wedges, here or later */
    deadman::init();
    /* The management bus, first: the layers register their providers on it
       as they come up. The bus itself may have been made earlier still, by
       a module the boot's test of modules loaded; this puts its command in
       front of whoever runs one. Then the kernel's own provider. */
    mgmt::init();
    /* The message channel: the table of mailboxes, and its `ipc` command */
    ipc::init();
    system::init();
    /* The pool itself was seeded from Main2 (rust_random_setup); this puts
       its `random` and `entropy` commands in front of whoever runs one. */
    random::init();
    /* The partition table reader: its own entry point is called from the
       boot path, and this puts its shell command in front of whoever runs
       one. */
    block::init();
    fs::init();
    net::init();
    sha256::init();
    #[cfg(target_arch = "x86_64")]
    bootctl::init();
    crc32::init();
    nvme::init();
    ata::init();
    ahci::init();
    usb::init();
    virtio_rng::init();
    virtio_blk::init();
    virtio_net::init();
    virtio_scsi::init();
    // On x86 the BSP selects the network allocation node around this
    // step. Keep the existing single-node boot order on arm64.
    #[cfg(target_arch = "aarch64")]
    {
        mlx5::prepare(usize::MAX, usize::MAX, usize::MAX, 0, 0);
        rust_pci_nics_init();
        for slot in 0..mlx5::count() { mlx5::probe(slot); }
        rust_pci_nics_finish();
    }
}

#[no_mangle]
pub extern "C" fn rust_mlx5_prepare(rss: usize, tx: usize, rx: usize, auto_cpus: usize, frames: usize) -> usize {
    mlx5::prepare(rss, tx, rx, auto_cpus, frames)
}

#[no_mangle]
pub extern "C" fn rust_mlx5_count() -> usize { mlx5::count() }

/// # Safety
/// The BSP holds a private copy of the validated table extent for this call.
#[no_mangle]
pub unsafe extern "C" fn rust_mlx5_discover(table: *const u8, bytes: usize) {
    // SAFETY: the C++ caller copied exactly bytes into a live allocation.
    let dsdt = unsafe { core::slice::from_raw_parts(table, bytes) };
    mlx5::discover(dsdt);
}

#[no_mangle]
pub extern "C" fn rust_mlx5_node(slot: usize) -> usize {
    mlx5::node(slot).unwrap_or(usize::MAX)
}

#[no_mangle]
pub extern "C" fn rust_mlx5_probe(slot: usize) { mlx5::probe(slot); }

#[no_mangle]
pub extern "C" fn rust_pci_nics_init() {
    r8168::init();
    r8125::init();
    igb::init();
    ixgbe::init();
    mlx4::init();
}

#[no_mangle]
pub extern "C" fn rust_pci_nics_finish() {
    mlx5::finish();
    /* The 82574L and the PCI/PCI-X 8254x. As with virtio-net and igb,
       the first free ethN goes to the first card probed. */
    e1000e::init();
}

#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub extern "C" fn rust_tco_init() {
    use kcore::once::Once;
    use kcore::tco_wdt::TcoWatchdog;
    use kcore::timer::Timer;
    use kcore::time::Duration;

    /* An ACPI WDAT table means the firmware owns the watchdog and expects
       the OS to drive it through WDAT instructions -- which nos does not
       implement.  Grabbing the TCO registers underneath it would be fighting
       the platform over the same hardware, so stand down; Linux skips the
       native iTCO driver on these systems for the same reason. */
    if kcore::acpi::has_firmware_watchdog() {
        kcore::klog!(0, "TCO watchdog: ACPI WDAT present, firmware owns the watchdog");
        return;
    }

    let wdt = match TcoWatchdog::probe() {
        Some(w) => w,
        None => {
            kcore::klog!(0, "TCO watchdog: not found");
            return;
        }
    };

    kcore::klog!(0, "TCO watchdog: TCOBASE 0x{:04X} via {}{}",
        wdt.base(), wdt.source().as_str(), wdt.no_reboot().as_str());

    /* The timer can run as soon as it is registered. Publish the
       watchdog to it only after the hardware has been programmed. */
    static WATCHDOG: Once<TcoWatchdog> = Once::new();

    fn kick_wdt(slot: &'static Once<TcoWatchdog>) {
        use core::sync::atomic::{AtomicBool, Ordering};

        let Some(wdt) = slot.get() else { return };

        /* ~16 ticks (0.6s each) have elapsed since the last kick, so a
           count still at the armed value means the timer never ran
           (chipset-specific NO_REBOOT clearing failed) and a hang will
           not reset the machine.  Warn once. */
        static WARNED: AtomicBool = AtomicBool::new(false);
        if !wdt.is_counting() && !WARNED.swap(true, Ordering::Relaxed) {
            kcore::klog!(0, "TCO watchdog: timer not counting, reset-on-hang is not armed");
        }

        wdt.kick();
    }

    /* Secure the kick timer BEFORE arming the hardware: a timer failure
       after start() would leave the watchdog counting with nobody kicking
       it -- a spontaneous, unattributable hard reset ~30-60s into boot on
       machines where NO_REBOOT was cleared. Kick every 10 seconds against
       a 30-second timeout. */
    let period = Duration::from_secs(10);
    match Timer::start_for(period, &WATCHDOG, kick_wdt) {
        /* Dropping the handle would stop the timer (and the unkicked
           watchdog would then reset the machine); leak it so the kick
           runs for the kernel's lifetime. */
        Some(t) => {
            wdt.start(30);
            assert!(WATCHDOG.set(wdt).is_ok(), "TCO watchdog initialized twice");
            t.leak();
            kcore::klog!(0, "TCO watchdog: started, timeout=30s");
        }
        None => {
            kcore::klog!(0, "TCO watchdog: kick timer unavailable, not arming");
        }
    }
}

fn test_cpu_peers() {
    use kcore::cpu;
    let online = cpu::online_mask();
    for index in online.iter() {
        let p = cpu::peers(index);
        assert!(p.threads.contains(index as usize));
        assert!(p.l3.is_empty() || p.l3.contains(index as usize));
        assert!(!(p.preferred & online).is_empty());
        assert_eq!(p.preferred & !online, cpu::CpuSet::EMPTY);
        for other in p.threads.iter() {
            assert_eq!(cpu::peers(other).threads, p.threads);
        }
        for other in p.l3.iter() {
            assert_eq!(cpu::l3_siblings(other), p.l3);
        }
    }
    assert!(cpu::peers(u32::MAX).preferred.is_empty());
    let worker = kcore::task::spawn_near_with("test/near", Some(cpu::id()), online, |cpus| {
        assert!(cpus.contains(cpu::id() as usize));
    }).expect("spawn with soft affinity");
    drop(worker);
}

#[no_mangle]
pub extern "C" fn rust_test() {
    hello::test();
    test_cpu_peers();
    deadman::selftest();
    mgmt::selftest();
    ipc::selftest();
    /* A mailbox and a block queue on one task's event: once there are tasks
       and other CPUs to wake it from */
    one_event::selftest();
    /* Every layer has registered its provider by now: each read of each
       answered, as JSON */
    system::selftest();
    random::selftest();
    /* CRYPTOGAMS' ChaCha20-Poly1305: its known answers on every code path
       this CPU has, and each path against the integer one */
    crypto::selftest();
    sha256::selftest();
    crc32::selftest();
    frames::selftest();
    ring::selftest();
    trace::selftest();
}

/// The AHCI HBAs' MSI checked and their error-handling tasks started:
/// once tasks run, before the disks' partitions are probed again.
#[no_mangle]
pub extern "C" fn rust_ahci_start() {
    ahci::start();
}

/// The AHCI HBAs' error-handling tasks stopped and waited for: on the way
/// down, once nothing writes the disks but `rust_fini`'s flush.
#[no_mangle]
pub extern "C" fn rust_ahci_stop() {
    ahci::stop();
}

/* Contract: rust_fini must be the last thing before halt.  Block/net
   registrations are permanent, so the C++ ops tables keep pointing at the
   devices freed here -- any I/O issued after this call is a use-after-free.
   `power_off` is 1 when the halt cuts the power and 0 for a reset: a SATA
   disk is put in standby for the one, as Linux does, and left spinning for
   the other. */
#[no_mangle]
pub extern "C" fn rust_fini(power_off: i32) {
    nvme::shutdown();
    ata::shutdown(power_off != 0);
    ahci::shutdown(power_off != 0);
    r8168::shutdown();
    r8125::shutdown();
    igb::shutdown();
    ixgbe::shutdown();
    mlx4::shutdown();
    mlx5::shutdown();
    e1000e::shutdown();
}
