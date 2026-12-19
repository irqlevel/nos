# Boot

How the kernel gets from the firmware's first instruction to `boot: complete`,
on both architectures. The short version of the flow is in
[CLAUDE.md](../CLAUDE.md); this is the long one, in the order the code runs,
with the ordering constraints that are not obvious from reading it.

Three markers divide the boot, and the smoke tests
(`tests/smoke-test.sh`, `tests/smoke-arm64.sh`) assert all three in
order: **`After test`** (the self-tests passed), **`Preempt is now on`**
(the scheduler is live and the APs are up), **`boot: complete`** (the boot's
initialization and network services are done; the interactive shell starts next).
A `PANIC:` anywhere fails the run.

## x86-64: from GRUB to long mode

GRUB loads `kernel64.elf` over Multiboot2 and jumps to `Start32` in
`arch/x86_64/boot64.asm` — 32-bit protected mode, paging off, the kernel
sitting at its physical load address while being linked at
`0xFFFF800001000000`.

The Multiboot2 header asks GRUB for a 1024x768x32 framebuffer and declares
EGA text acceptable. Both tags are marked optional, which is what lets the
same image boot under BIOS (GRUB keeps text mode) and under UEFI (there is
no text mode, so the framebuffer request is the only way to get a console at
all — without the tag GRUB reports no framebuffer and everything written to
`0xB8000` lands in plain RAM).

`Start32` then:

1. Saves the Multiboot signature (`eax`) and info pointer (`ebx`) into
   `mbsig`/`mbinfo` — the only two registers the protocol hands over.
2. Takes a stack slot out of `.trampolinedata` with a `lock xadd` on
   `stack_counter`. The BSP takes one 4 KiB page and the APs reuse a
   second page. The BSP starts one AP at a time and waits for it to
   report running on its own stack before the next start. A timeout ends
   the sequence. This keeps both pages below the low-memory limit even
   with 256 CPUs.
3. `check_multiboot`, `check_cpuid`, `check_long_mode` — each prints `ERR:`
   and a digit to the screen and hangs, which is all the diagnosis available
   before there is a console.
4. `setup_low_page_tables` / `setup_high_page_tables` build the bootstrap
   map: P4[0] and P4[256] each point at a PDPT of four page directories of
   512 2 MiB pages — the first 4 GiB identity-mapped, and the same 4 GiB
   again at `KERNEL_SPACE_BASE` (`0xFFFF800000000000`). Everything is mapped
   write-back on purpose: the MTRRs keep the MMIO holes uncached on real
   hardware, and setting PCD here would run the entire kernel uncached on
   bare metal.
5. `enable_paging` loads CR3, sets CR4.PAE and CR4.MCE, sets EFER.LME, then
   turns on CR0.PG **and clears CD/NW in the same write**. A processor comes
   out of INIT with caches disabled; firmware clears that for the BSP long
   before GRUB runs, so only APs arrive here that way — and only on real
   hardware, since KVM and TCG both ignore CD. CR4.MCE matters for the same
   reason: without it a machine check puts the processor into shutdown,
   which the platform turns into a reset indistinguishable from a
   spontaneous reboot.
6. `lgdt gdt64` and a far jump to `long_mode_start`, which zeroes the data
   segment registers and calls `main_x86_64(mbinfo)`.

`main_x86_64` (`kernel/main.cpp`) points GS at a per-CPU slot that reads as "not
set up yet" (`per_cpu_setup_boot` — a GS base left as whatever firmware had
would make "which CPU am I on" a wild read), switches from the 4 KiB
trampoline stack to this CPU's 32 KiB static stack out of `Stack[MAX_CPUS][]`,
and calls `main2`.

## x86-64: `main2`, on the BSP

The order below is load-bearing; the notes say why.

| Step | Why here |
|---|---|
| `Panicker` / `Watchdog` singletons | Instantiated before anything can need them — static constructors do not run in this kernel |
| Poison the static stacks | `stack_probe::poison` fills them with a pattern; what survives is what a stack never reached, which is what `stacks` reports later. The stack this code is running on is filled only up to a margin below the current SP |
| `BuiltinPageTable::setup()` + `set_cr3` | The kernel's own copy of the 4 GiB linear map replaces GRUB's tables, which are about to be overwritten |
| GDT, exception handlers, IDT | From here a fault is a panic report instead of a triple fault |
| PIC remap + disable | The 8259s are moved out of the exception vectors and then masked; interrupts come from the IOAPIC |
| `Dmesg::setup()` | The ring buffer, so every trace from here is recoverable after the fact |
| `grub::parse_multi_boot_info` | The firmware memory map, the framebuffer, the kernel image bounds, and the command line — which is what `Parameters::parse` reads. Until this point the trace level is necessarily the default |
| `microcode::load_on_bsp` | Intel's microcode, from the module GRUB loaded beside the kernel as `ucode`, read through the bootstrap map -- a module is below 4 GiB -- before the page allocator can hand its pages out; the update for this CPU copied into the image for the APs (see below) |
| `Netconsole::setup()` | Armed as soon as the command line is known, so the log is buffered from the beginning and can be shipped once the link comes up |
| `BuiltinPageTable::map_high_ram()` | Extends the bootstrap map over RAM above 4 GiB in 1 GiB blocks. It could not run in `setup()` — there was no memory map yet |
| `PageTable::setup()` + `set_cr3` + `setup_free_pages_list()` | The real 4-level page table, the page-descriptor array, and the free list. See [Paging](paging.md) |
| W^X | `enable_wx_support` (EFER.NXE), `setup_memory_types` (PAT entry 4 = write-combining), `setup_serializing_lfence` (AMD: DE_CFG bit 1, traced when the firmware left it clear), `setup_cpu_performance` (Intel: HWP on, the CPU asked for its whole range of clocks, turbo included, and left to pick in it -- see below), then `protect_range` three times: text RX, rodata RO+NX, data RW+NX. The first two must precede the first `map_mmio_region` — an NX bit without NXE faults as reserved, and a write-combining PTE needs the PAT entry to exist. The third makes `lfence; rdtsc` ordered on an AMD CPU, as Linux makes it: without it a guest's TSC read runs ahead of the load before it, and a guest across two CCXs measured its CPUs' TSCs 2052 cycles apart and gave the TSC up |
| `Screen::setup()` | Picks EGA text (BIOS) or the pixel framebuffer (UEFI). Needs `map_mmio_region`, so it cannot be earlier; must be on the BSP before the APs start, so it cannot be later |
| `Acpi::parse()` | RSDP, the RSDT or XSDT, and of the tables it lists the four this kernel reads -- the MADT, the FADT, the HPET table, the WDAT: the LAPIC address, the IOAPIC (the one whose pins start at GSI 0), the IRQ→GSI overrides, and one `CpuTable::insert_cpu` per enabled local APIC or local x2APIC entry — which is how the kernel learns how many CPUs it has. The tables are read once, through the tmp_map window, and let go of: what is kept is the values, and the two APICs' pages. A table past the physical address space or longer than 64 KiB is skipped and said; a MADT that is missing, malformed or names no IO-APIC is the one failure, and a panic here |
| `PageAllocatorImpl::setup()` + `AllocatorImpl` | The heap. Nothing may allocate before this line |
| `Hpet::setup()` | Needs the heap for its MMIO mapping |
| `halt_tco_watchdog()` | Stops the PCH's TCO watchdog before the self-tests. Both this code and the Rust driver write zero to `NMI_NOW`. The driver keeps the watchdog halted until it has a periodic timer to service it and has loaded the new timeout. |
| `test::test()` | The boot self-tests (`kernel/test.cpp`). `After test` is printed immediately after |
| `Pci::scan()` | Enumerate the bus |
| Console observers | `console=` decides whether the shell listens on the keyboard, the serial line, or both |
| `Lapic::enable()`, `set_bsp_index` | The BSP keeps x2APIC when active or requests it for IDs above 254 or `x2apic=on`. APs follow the BSP. GS holds the logical index. CPU 0 is the BSP and the remaining enabled CPUs follow MADT order. Split lock detection uses these indices ([below](#split-locks)) |
| `cpu.Run(bp_startup)` | The BSP turns itself into its own idle task and never returns from here |

(The GDT, the exception table and the IDT are re-saved once more after the
page-table switch, between `setup_free_pages_list` and `Screen::setup`.)

## x86-64: `bp_startup`, the BSP idle task

Everything below runs in task context, which is what lets it allocate, block
and take mutexes.

- The TSS, so `#DF` has an IST stack.
- The IOAPIC is enabled and the tick source chosen: HPET in legacy
  replacement mode if there is one, otherwise the PIT. Both land on the GSI
  that ACPI maps ISA IRQ 0 to. HPET setup checks that the legacy route
  sticks and that the counter advances before taking the line. A failed
  check returns the line to the PIT.
- The 8042 keyboard takes vector 0x21, the
  serial port 0x24 -- and from then on a log line waits for no UART
  (`Serial::start_tx_interrupt`): it goes into the driver's ring, 256 KiB,
  and out of it into the 16550's FIFO as the FIFO's "empty" interrupt asks,
  a timer looking every 100 ms for one that never came. Until then, and
  before this change for good, a line waited for its bytes at 115200 baud
  -- 8 ms a line, nine of Newton's sixteen seconds of boot, its COM1 wired
  to nothing. A ring that fills makes its writer wait for room, as every
  writer once did; a panic sends the ring's newest 2 KiB before its report
  and says how much it skipped, and a halt or a reset the newest 8 KiB,
  every line after it waited for again. Writers wait for the FIFO outside
  the serial lock and check it again under the lock in case an interrupt
  or another writer has refilled it.
- virtio-blk and virtio-scsi come up and their partitions are probed.
- `rust_netframe_pool_setup()` builds the pool sized by `netframes=`
  and tests reuse of a module frame before
  any driver can want a frame — the Rust NIC drivers too, which fill their
  receive rings as they come up; built after them, those rings started out
  as heap frames that each cost a TLB shootdown to free.
- `rust_init()` brings up the Rust drivers — NVMe, r8168, r8125, igb, e1000e.
- virtio-net and virtio-rng.
- The IPI vector (0xFE), the LAPIC timer vector (0xFD) and the LAPIC
  spurious vector (0xFF) get their IDT entries, and interrupts are enabled.
- `time_init()` calibrates the TSC against HPET or PIT channel 2. It prefers
  kvmclock, then the invariant TSC, then HPET and finally the PIT. When the PIT
  is the only clock, channel 0 switches to 1 kHz to resolve short sleeps.
  The scheduler still ticks at 100 Hz. Once the local APIC timers take
  over, the PIT advances the clock without broadcasting IPIs.
- `Lapic::calibrate_timer()` and `start_timer` — this CPU's own tick: its
  local APIC's timer, one-shot, armed for each tick and for each deadline a
  task on the CPU sleeps to (`Cpu::local_timer_start`, [the
  scheduler](scheduler.md#the-local-timer)). It has to precede `start_all` so
  an AP can start its own timer as it comes up. Both calibration loops
  bound the number of polls independently of the clock. A TSC timeout
  leaves the other clock sources available. A stalled boot clock during
  LAPIC calibration stops boot with a diagnostic because AP startup
  would also wait on that clock.
- `CpuTable::start_all()` unless `smp=off`; `maxcpus=N` caps how many.
- `IrqBalance::balance()` spreads the device IRQs recorded so far across the
  CPUs that are now running. See [Interrupts](interrupts.md).
- `preempt_on()` → **`Preempt is now on`**. Until this line `schedule()` is a
  no-op, and the APs are spinning in `preempt_on_wait()`.
- An IPI round trip to every other CPU, `test::test_multi_tasking()`,
  `rust_test()`.
- `SoftIrq::init()` creates one softirq task per running CPU. Block I/O
  completions and the receive path run there, so several things below this
  line would silently do nothing above it: `PartitionDevice::ProbeNew()`
  (the disks that appeared during `rust_init`), `MountRootFs()` (the root
  filesystem `root=` names, which may well be on one of those disks — see
  [Filesystems](filesystems.md)) and `disk_log::setup()` are here for exactly
  that reason.
- `Tcp::Init()`, then xHCI (unless `usb=off`) — on a laptop with no PS/2
  controller the USB keyboard is the only way in, so enumeration happens
  here, synchronously, while trace output still reaches the console.
- Netconsole and the UDP shell start if their parameters were given, the
  page-zeroing tasks start, and `tracepoints=` enables its events.
- **`boot: complete`**, then the shell task starts and the BSP drops into its
  idle loop, watching for a `poweroff`/`reboot` request from the shell. The
  order keeps the shell's console suppression from hiding the completion line
  and the boot tracepoint report.

## x86-64: the application processors

`CpuTable::start_all` (`arch/x86_64/cpu_start.cpp`) walks the CPUs ACPI
reported and brings them up **one at a time**: INIT, 10 ms where the CPU
wants them, then up to two SIPIs 200 µs apart pointing at `ap_start16 >>
12`, then poll for up to a second. The 10 ms after INIT are the MP
specification's, for parts before Intel's family 6 and AMD's 0Fh; Linux
waits none from those on (`smp_quirk_init_udelay`), nor does nos
(`init_delay_needed`, by `cpu_vendor` and `cpu_family` in `cpuid.h`) -- on
Newton's 48 CPUs they were half a second of the boot. One at a time buys
two things — the trace line names the CPU being poked, so a machine that
dies during bring-up says which one it choked on, and the APs no longer
race each other through the dmesg lock and the heap on their way up.

The AP path is the BSP's, minus the parts that only happen once:

`ap_start16` (16-bit real mode, page-aligned below 1 MiB — the SIPI vector is
a page number) → `gdt32` → protected mode → `ap_start32`, which **reloads
SS/DS/ES before touching the stack**: the far jump reloaded only CS, and the
post-INIT descriptor caches would truncate ESP mod 64K and write straight
into the boot page tables → `AllocStack` → `enable_paging` on the same
bootstrap tables → `gdt64` → `ap_main`.

`ap_main2` is where the ordering matters again. Until it loads CR3 this CPU
is still on the boot table, which maps exactly two 4 GiB windows — and the
console may not be in either of them (a Raptor Lake iGPU aperture sits at
`0x40_0000_0000`). An AP has no IDT yet, so a page fault there is a triple
fault: the machine resets during `start_all` with nothing on the screen and
nothing in any log. Hence: NXE, then the kernel page table, then GDT and
IDT, then the microcode the BSP kept, then the PAT and serializing LFENCE,
as the BSP has them, and only then anything that can print -- what the
microcode did among the first. After that the LAPIC, kvmclock for this
vcpu, its clock (HWP), its TSS, and `cpu.Run(ap_startup)`.

**The clock.** An Intel CPU runs at the ratio firmware last asked for until
something asks for another, and firmware asks for the base clock: on the
EX44 every core ran at 2.5 GHz under nos, where Linux on the same box, with
its `intel_pstate`, ran a P-core's busy loop at 4.8 -- twice as fast -- and
an E-core's at 3.5. Every CPU, the BSP and each AP, now turns on hardware
P-states (HWP: Skylake and later) and asks for the whole range its
capabilities register gives, lowest to highest, with no desired level --
the CPU picks its clock itself, as busy as it is -- at the preference
`intel_pstate` gives by default, balanced performance. Each CPU's range is
read on that CPU: a hybrid part's two kinds of core give different ones, in
units of their own. Nothing is done under a hypervisor, on a CPU without
HWP (its clock stays firmware's), or with `hwp=off`; turning HWP on cannot
be undone short of a reset. arm64 leaves the clock to firmware. On the EX44
a guest's busy loop now takes 3.06 s on a P-core where it took 5.55 (Linux:
2.81), and 4.57 on an E-core where it took 6.45 (Linux: 4.45); what is left
of Linux's lead is not measured -- nos idles in HLT, with none of the deeper
C-states. HWP is turned on before any other of its MSRs is read: the SDM
allows none of them before, and a first version that read its capabilities
first never answered from its boot on the EX44, which had to be reset by
hand.

**The microcode.** A CPU runs the microcode firmware loaded until something
loads a newer one, and firmware's is as old as the firmware: the EX44 ran
its firmware's 0x3a under nos, where its Linux loads 0x3e, of October 2025
-- and a mitigation the kernel or a guest relies on is only as good as the
microcode under it. So nos loads Intel's update as Linux does from its
initramfs, early and on every CPU. `nos-install` puts the machine's own
file from the server's `/lib/firmware/intel-ucode` at `/boot/ucode`
([Install](install.md)), GRUB loads it beside the kernel as the module
`ucode`, and the BSP, right after the Multiboot2 information is read,
chooses its update from it (`arch/x86_64/microcode_file.cpp`): every update
in the file is held to the format -- the header's and the loader's
versions, its sizes, its checksum, an extended signature table's -- before
anything in it is believed, the walk stops at the first that is not sound,
and of those before it the newest for this CPU's signature and platform is
the one, if it is newer than what the CPU runs. The BSP copies it into the
kernel image -- 1 MiB is kept for it; a client part's is a few hundred KiB
-- since the module's pages are the page allocator's from then on, loads it
(IA32_BIOS_UPDT_TRIG) and checks the CPU now runs its revision; each AP
loads the same update as it comes up, held to the format and to its own CPU
again. Both say what they did: `microcode: revision 0x3a -> 0x3e, of
2025-10-12` on the BSP, a line on each AP. A CPU shares its microcode with
others -- a core's two threads, an E-core module's four cores -- and the
first of them to load it loads it for all: on the EX44 a P-core's first
thread and an E-core module's first core load it, and the rest find they
run it already. Nothing is loaded under a hypervisor, whose CPU's microcode
is the host's, on a CPU that is not Intel's, or with `ucode=off`; arm64 has
none to load. `cpp-fuzz.py`'s `ucode` target holds the file's reading to
the SDM.

`ap_startup` arms this CPU's LAPIC timer, enables interrupts, publishes
itself as running, waits for `preempt_on` on the BSP, runs the multitasking
self-test and enters the idle loop.

`ap_started_flag` is incremented at five points along that path; if `start_all`
gives up, its value says how far the AP got.

### Split locks

A split lock is a locked access across two cache lines: a `lock add` on a
dword 62 bytes into a line, an `xchg` the same. No cache can do it alone,
so the CPU takes the bus from every core for the length of the access, and
every other core's memory accesses wait on it. Intel's parts since Ice
Lake's servers and Tremont can raise an #AC on one instead
(`IA32_CORE_CAPABILITIES` bit 5, behind CPUID leaf 7's EDX bit 30, says
so; `MSR_TEST_CTRL` bit 29 turns it on): of the machines here the EX44's
and Hertz's. Every CPU that has it turns it on as it comes up
(`hal::setup_split_lock_detect`) -- the BSP after its local APIC, an AP
likewise and only where the BSP has it -- and the boot says how many do:
`cpu: split lock detection on 20 of 20 cpus`. The MSR is a core's, its two
threads' alike. Under a hypervisor nothing is turned on, as Linux's
`split_lock_setup` has it: one that lists the capability need not take the
MSR's write, and a #GP there would be a panic at boot.

- **In the kernel**, which runs nothing in ring 3 -- the only ring CR0.AM
  and RFLAGS.AC check alignment in -- an #AC is a split lock, and a bug: a
  panic that names it, `EXC: split lock -- a locked access across two cache
  lines -- rip ...`. `panic splitlock` makes one, to see that it does.
- **In a guest of `hv`'s** the #AC is a VM exit (the hypervisor intercepts
  #AC anyway, for CVE-2015-5307), and hvarch tells a split lock from the
  guest's own alignment check -- CR0.AM and RFLAGS.AC set in ring 3, given
  back to the guest as before -- as KVM's `vmx_guest_inject_ac` does
  (`Guest::read_split_lock`). An #AC the guest never asked for would kill
  it: a Linux kernel dies of one in kernel mode. So a split lock is said in
  the hypervisor's file log instead, `/logs/hv.log` ([File logs](logs.md))
  -- `vm 3 (web): a split lock at rip 0x... on its cpu 1`, once every five
  seconds a VM at most, with how many came between -- and
  the guest is stepped past it: the CPU's detection off for that one
  instruction, the monitor trap flag on to end the run right after it, the
  detection on again at that exit, interrupts off throughout
  (`Guest::step_split_lock`). An event the entry delivers -- an interrupt
  due then -- ends the step before the instruction runs, and the guest
  raises the split lock again and is stepped again: what the guest report's
  `splitlock` line counts is #ACs, a little over the instructions -- a Linux
  guest's 3000, each run once, were 3005 on the EX44. Its sibling thread's
  detection is off with it for that instruction, so a split lock of the
  sibling's in that window goes unseen -- never wrongly said. A guest's
  CPUID does not offer the feature: it neither sees nor sets the MSR.
  `hv run splitlock` is the check, the guest report's `splitlock` line the
  count.

`splitlock=off` leaves the detection off: no panic, no warning, every split
lock as slow as the bus makes it.

## arm64: from the Image header to EL1

The arm64 build boots over the Linux `Image` protocol: `_head` in
`arch/arm64/boot.S` carries the `ARM\x64` magic and the load offset, and the
loader (QEMU, or a real bootloader) enters at `Start64` with the DTB pointer
in `x0`, MMU off, at the load address.

- If entered at EL2, drop to EL1h: `HCR_EL2.RW` (EL1 is AArch64),
  `CNTHCTL_EL2` so the timers are usable at EL1, `CNTVOFF_EL2 = 0`, and
  `ICC_SRE_EL2` so GICv3 system-register access from EL1 does not trap —
  that one resets with Enable=0 on real hardware.
- A known-good `SCTLR_EL1` either way: a direct EL1 entry inherits the
  implementation's reset value, and SA/A/WXN/EE vary by part.
- Zero BSS — the bootstrap tables live in it.
- Build the bootstrap translation, mirroring x86's: **TTBR1** L0[256] → L1
  with four 1 GiB blocks at `KERNEL_SPACE_BASE + phys`, block 0
  Device-nGnRE (so the PL011, the GIC and the virtio-mmio slots are visible
  immediately) and blocks 1–3 Normal write-back; **TTBR0** an identity 1 GiB
  block over the kernel, live only for the instant the MMU turns on.
- MAIR and TCR (48-bit both halves, 4 KiB granules), then clean the four
  table pages out of the D-cache by line — the stores went straight to
  memory with the MMU off, but reset-time cache contents are architecturally
  UNKNOWN and could shadow them once SCTLR.C goes on — invalidate TLB and
  I-cache, and set SCTLR.M|C|I.
- Branch to the link-time (virtual) address, then set **TCR.EPD0** to
  disable TTBR0 walks for good. A live identity alias would keep kernel RAM
  writable *and* executable at its physical address, straight past W^X, and
  would let wild low-half pointers hit RAM instead of faulting.
- Cache the CPU index in `TPIDR_EL1`, set SP to `boot_stack_top`, and call
  `main_arm64` with the DTB as a linear-map VA.

## arm64: `main_arm64` and `bp_startup_arm`

`main_arm64` (`arch/arm64/main_arm64.cpp`) is the `main2` twin. It installs
the EL1 vectors, poisons the boot stack, and parses the device tree
(`Board::setup`) for memory regions, the CPU list, the PL011, the GIC
distributor/redistributors, the ITS, the virtio-mmio slots, the PCIe ECAM
window and the kernel command line. It takes of the tree only what the
kernel can act on -- register windows the linear map reaches, interrupts
its 256-entry table can take, bus numbers that are bus numbers -- and every
read of a property is bounded by the property's length (`Fdt::Prop`); what
it refuses is left to the QEMU virt fallbacks and counted, and the boot
says how many (`dtb: N values refused`). Each virtio-mmio slot needs a
valid shared peripheral interrupt. The kernel skips a slot with a missing
or unusable route. `TPIDR_EL1` is then re-seeded with this
CPU's *linear* index from the DTB CPU list — `boot.S` could only guess
MPIDR.Aff0, which is right on QEMU virt and wrong on clustered-affinity
hardware.

From there it follows the x86 sequence: early PL011, dmesg, parameters,
netconsole, bootstrap map + `map_high_ram`, the real page table, W^X, the page
allocator, `time_init`, `test::test()`, then the GICv3, the ITS (unless
`its=off`), PCIe over ECAM, the CPU table from the DTB, and
`cpu.Run(bp_startup_arm)`.

One arm64-only step: `install_early_device_block` copies the device GiB into
the real table *before* the translation root is switched, so the UART does
not disappear mid-boot.

`bp_startup_arm` sets up the generic timer (per-CPU by construction, so
`set_per_cpu_timer` is unconditional), the PL011 interrupt, the virtio-mmio
devices discovered from the DTB slots, then `start_all`, `preempt_on`, the
self-tests, `rust_init`/`rust_test`, softirqs, TCP, netconsole and the UDP
shell — prints `boot: complete`, and only then starts the shell, as on x86.

APs come up through PSCI `CPU_ON`, with the CPU index passed as the context
argument, landing at `secondary_entry`. The BSP publishes the kernel
translation root in `arm64_ap_ttbr1` and a stack top per CPU in
`arm64_ap_stack_top[]`, and cleans both to the point of coherency — the
secondary reads them with the MMU and caches off. `ap_main_arm64` then
installs the vectors, runs `Gic::cpu_init` for its own redistributor, and
enters `ap_startup_arm`, which arms its own generic timer and idles.

## What to do when it does not boot

Bisect with the kernel command line rather than with rebuilds — see
[Kernel parameters](kernel-parameters.md):

- `smp=off` / `maxcpus=2` — is it the AP bring-up?
- `loglevel=4` — the boot itself is the chatty part; the runtime `loglevel`
  command cannot help with a boot that already happened.
- `console=vga` / `console=serial`, `usb=off`, `its=off` — take a subsystem
  out of the path.
- `netconsole=ip:port` with `nctail=N` — on a machine with no serial port,
  this is the only way to see the log of a boot that dies. See
  [Netconsole](netconsole.md) and [Debug](debug.md).
