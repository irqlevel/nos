//! Guests of a few bytes that the hypervisor carries to show itself working.
//!
//! Each is a handful of instructions -- assembled once with NASM, or clang
//! where a listing says so, and kept here as bytes beside the source they
//! came from -- put in a VM of its own, run until it stops, and checked
//! against what it was told to do. They began as the first two rungs of
//! `plans/03-hypervisor.md` -- a guest that exits where it was told to, and
//! a guest in long mode under nested paging -- and grew a guest for each
//! thing the hypervisor does that a guest can see go wrong: the host still
//! the host when a guest goes wrong on purpose, two CPUs and their IPIs, the
//! IO-APIC, posted interrupts, the CPU's own state switched between guests.
//! Which there are is `names()`, and what each runs and is held to is the
//! table in docs/hypervisor.md ("The built-in guests") -- kept there, and
//! not here as well, where a second list fell behind.
//!
//! Every one starts in long mode with paging on, as a 64-bit Linux kernel
//! is started -- but for the second CPU of `smp`, `posted`, `avx` and
//! `pkru`, which starts where a start-up IPI starts every CPU, in real
//! mode. QEMU's TCG before 9.2 does not put the accesses of a guest with
//! paging off through the nested table at all -- it takes a guest physical
//! address for a host one -- so a real-mode guest there runs out of the
//! host's memory: those four, like a Linux guest of more than one CPU, need
//! 9.2 or later under TCG (`hv-test.py` refuses an older one; `hv run`
//! typed by hand does not), and a CPU's own extension anywhere else.
//!
//! A runner keeps its vCPUs and VMs where they were made, on the heap
//! (`second_cpu`, `vm_onto`), and its frame is words: holding them by value
//! -- popped, moved into a task's context, moved again -- the runners had
//! 22 to 29 KiB of frame, of the 60 KiB a task's stack has.

use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::fmt::Write;

use hvarch::Result;
use kcore::time;
use kcore::cpu::CpuSet;

use crate::devices::Uart;
use crate::machine::Machine;
use crate::memory::GuestMemory;
use crate::mmio;
use crate::run::{Counts, GuestCpu, Host, LinuxGuest, Stop as GuestStop, Stopped};
use crate::smp::Doorbells;
use crate::svm::{Exit, LongMode};
use crate::vm::{Backend, Refusal, Vm};

/// COM1's port base: the serial console a guest's `console=ttyS0` writes to.
const COM1: u16 = 0x3F8;

/// The port a guest writes its text to, as Bochs and QEMU's debugcon have
/// it. Reading it answers its own number, which is how a guest tells that it
/// is there.
const DEBUG_PORT: u16 = 0xE9;
/// A CPUID leaf only this hypervisor answers, and what it answers: EAX, EBX,
/// ECX and EDX, four bytes each.
const CPUID_LEAF: u64 = 0x4E4F_5300;
const CPUID_ANSWER: &[u8; 16] = b"nos hypervisor\0\0";
/// The hypercall the `hypercall` guest makes.
const HYPERCALL: u64 = 0x4E4F_5301;
/// The most of what a guest says that is kept: a guest that talks for its
/// whole budget is not a reason for the host to run out of memory.
const SAID_MAX: usize = 256;

const KIB: u64 = 1024;
const MIB: u64 = 1024 * KIB;
const GIB: u64 = 1024 * MIB;

/// Every vector: for a guest whose every fault is a finding.
const ALL_EXCEPTIONS: u32 = u32::MAX;

/// What stopped a guest for good.
#[derive(Clone, Copy, Debug)]
enum Stop {
    Halted { rip: u64 },
    Fault { gpa: u64, error: u64, rip: u64 },
    Shutdown { rip: u64 },
    Exception { vector: u8, error: Option<u32>, rip: u64 },
    MachineCheck { rip: u64 },
    /// It ran for as long as it was let, and the host stopped it.
    Budget,
    Refused(Refusal),
    SaveFailed(&'static str),
    /// `vmrun` refused the VMCB, which the checks before it did not catch.
    Invalid,
    /// An exit this harness has no answer for.
    Unexpected { exit: Exit, rip: u64 },
}

/// What happened while a guest ran.
struct Run {
    cpus: CpuSet,
    said: String,
    port_in: u32,
    port_out: u32,
    cpuid: u32,
    hypercall: u32,
    /// The host's own interrupts that took the CPU back from the guest.
    host: u32,
    /// Reads of an absent device answered with a page of all ones.
    absent: u32,
    /// Accesses of the `mmio` guest's device, decoded and performed; and
    /// its registers, as they were written.
    mmio: u32,
    dev: [u8; MMIO_DEV_BYTES],
    /// Time-stamp counter ticks spent performing those accesses -- the walk
    /// to the instruction, its fetch and decoding, the device -- while the
    /// CPU's entries are profiled; `hv bench mmio profile` splits it out.
    emulate: u64,
    /// `mov`s to and from CR8 stopped at and answered from the shadow TPR:
    /// under VT-x, which stops the guest there; AMD-V keeps the shadow
    /// itself and never stops.
    cr8: u32,
    /// The guest's registers at its hypercall: RAX, RBX, RCX, RDX, RSI, RDI,
    /// RBP, R8-R15.
    at_hypercall: Option<[u64; 15]>,
    /// The emulated serial console, and what the guest sent it.
    uart: Uart,
    serial: String,
    stop: Stop,
    ns: u64,
    /// How long it was let run.
    budget_ms: u64,
    /// Whether its whole state could be read as it stopped: under VT-x only
    /// on the CPU whose VMCS it is -- a task moved since cannot.
    whole: bool,
}

/// What the host answers the hypercall with, register by register in the
/// order above: a value of each register's own, so that one landing in
/// another's place shows.
fn answer(register: usize) -> u64 {
    0x1111_1111_1111_1111u64.wrapping_mul(register as u64 + 1)
}

fn cpuid_words() -> [u64; 4] {
    let mut w = [0u64; 4];
    for (i, word) in w.iter_mut().enumerate() {
        let b = &CPUID_ANSWER[i * 4..i * 4 + 4];
        *word = u32::from_le_bytes([b[0], b[1], b[2], b[3]]) as u64;
    }
    w
}

/// Run `vm` until it stops, answering what a guest of this harness asks.
fn run(vm: &mut Vm, machine: &Machine, budget_ms: u64) -> Run {
    let mut run = Run {
        cpus: CpuSet::EMPTY,
        said: String::new(),
        port_in: 0,
        port_out: 0,
        cpuid: 0,
        hypercall: 0,
        host: 0,
        absent: 0,
        mmio: 0,
        dev: [0; MMIO_DEV_BYTES],
        emulate: 0,
        cr8: 0,
        at_hypercall: None,
        uart: Uart::new(),
        serial: String::new(),
        stop: Stop::Budget,
        ns: 0,
        budget_ms,
        whole: false,
    };
    let start = time::boot_time_ns();
    let budget = budget_ms * kcore::consts::NS_PER_MS;
    let timed = vm.vcpu().profile().is_some();

    run.stop = loop {
        if time::boot_time_ns().saturating_sub(start) >= budget {
            break Stop::Budget;
        }
        let (exit, cpu) = match vm.enter(machine, None) {
            Ok(entered) => entered,
            Err(refusal) => break Stop::Refused(refusal),
        };
        run.cpus |= CpuSet::one(cpu as usize);
        let rip = vm.vcpu().save().rip;

        match exit {
            /* Taken by the host on the way out, with the guest's state
             * safely in the VMCB: straight back in. (Nothing kicks these
             * guests: none is entered with a `Kick`.) */
            Exit::Host | Exit::Kicked => run.host += 1,
            Exit::Io(io) if io.size == 1 && !io.string && Uart::owns(COM1, io.port) => {
                let v = vm.vcpu_mut();
                let offset = io.port - COM1;
                if io.input {
                    let byte = run.uart.read(offset);
                    let s = v.save_mut();
                    s.rax = (s.rax & !0xFF) | byte as u64;
                    run.port_in += 1;
                } else {
                    if let Some(byte) = run.uart.write(offset, v.save().rax as u8) {
                        /* Kept up to the same cap as the debug port's, and
                         * without an allocation that could fail by panicking. */
                        if run.serial.len() < SAID_MAX && run.serial.try_reserve(1).is_ok() {
                            run.serial.push(byte as char);
                        }
                    }
                    run.port_out += 1;
                }
                v.skip_io(&io);
            }
            Exit::Io(io) if io.port == DEBUG_PORT && io.size == 1 && !io.string => {
                let v = vm.vcpu_mut();
                if io.input {
                    let s = v.save_mut();
                    s.rax = (s.rax & !0xFF) | DEBUG_PORT as u64;
                    run.port_in += 1;
                } else {
                    let byte = v.save().rax as u8;
                    /* Kept up to its cap, and -- as the serial port's -- with
                     * no allocation that could fail by panicking. */
                    if run.said.len() < SAID_MAX && run.said.try_reserve(1).is_ok() {
                        run.said.push(if byte.is_ascii_graphic() || byte == b' ' { byte as char } else { '.' });
                    }
                    run.port_out += 1;
                }
                v.skip_io(&io);
            }
            Exit::Cpuid => {
                let v = vm.vcpu_mut();
                let exits = v.save().rax & 0xFFFF_FFFF == CPUID_LEAF;
                let words = if exits { cpuid_words() } else { [0; 4] };
                v.save_mut().rax = words[0];
                let r = v.regs_mut();
                r.rbx = words[1];
                r.rcx = words[2];
                r.rdx = words[3];
                v.skip_cpuid();
                if exits {
                    if let Err(e) = check_save_after_exit(v) {
                        break Stop::SaveFailed(e.0);
                    }
                }
                run.cpuid += 1;
            }
            Exit::Hypercall => {
                let v = vm.vcpu_mut();
                let r = *v.regs();
                run.at_hypercall = Some([
                    v.save().rax, r.rbx, r.rcx, r.rdx, r.rsi, r.rdi, r.rbp,
                    r.r8, r.r9, r.r10, r.r11, r.r12, r.r13, r.r14, r.r15,
                ]);
                v.save_mut().rax = answer(0);
                let r = v.regs_mut();
                for (i, reg) in [
                    &mut r.rbx, &mut r.rcx, &mut r.rdx, &mut r.rsi, &mut r.rdi, &mut r.rbp,
                    &mut r.r8, &mut r.r9, &mut r.r10, &mut r.r11, &mut r.r12, &mut r.r13,
                    &mut r.r14, &mut r.r15,
                ].into_iter().enumerate() {
                    *reg = answer(i + 1);
                }
                v.skip_vmmcall();
                run.hypercall += 1;
            }
            Exit::Hlt => break Stop::Halted { rip },
            Exit::NestedFault { gpa, error } if gpa & !(PAGE - 1) == MMIO_DEV => {
                /* The `mmio` guest's device: the access performed, the
                 * instruction decoded -- or, one that cannot be, stopped. */
                use hvarch::x86::svm::vmcb::npf;
                let t0 = if timed { hvarch::x86::cpu::rdtsc() } else { 0 };
                let mut bytes = mmio::Bytes::default();
                let op = match mmio::begin(vm.vcpu(), vm.memory(), gpa, error & npf::WRITE != 0, &mut bytes) {
                    Ok(op) => op,
                    Err(_) => break Stop::Fault { gpa, error, rip },
                };
                let at = (gpa - MMIO_DEV) as usize;
                let n = usize::from(op.size());
                let Some(regs) = run.dev.get_mut(at..at + n) else {
                    break Stop::Fault { gpa, error, rip };
                };
                let mut value = 0u64;
                if op.is_write() {
                    regs.copy_from_slice(&op.value.to_le_bytes()[..n]);
                } else {
                    for (i, b) in regs.iter().enumerate() {
                        value |= u64::from(*b) << (8 * i);
                    }
                }
                mmio::finish(vm.vcpu_mut(), &op, value);
                run.mmio += 1;
                if timed {
                    run.emulate += hvarch::x86::cpu::rdtsc().saturating_sub(t0);
                }
            }
            Exit::NestedFault { gpa, error } => {
                /* A read of the MMIO window with no device behind it is
                 * answered with all ones, as the Linux guest's loop answers
                 * one (`GuestMemory::map_absent`); anything else stops. */
                use hvarch::x86::svm::vmcb::npf;
                let plain_read = error & (npf::PRESENT | npf::WRITE | npf::FETCH) == 0
                    && error & npf::FINAL != 0;
                if plain_read && vm.memory_mut().map_absent(gpa).is_ok() {
                    run.absent += 1;
                    continue;
                }
                break Stop::Fault { gpa, error, rip };
            }
            Exit::Shutdown => break Stop::Shutdown { rip },
            Exit::Exception { vector, error } => break Stop::Exception { vector, error, rip },
            Exit::MachineCheck => break Stop::MachineCheck { rip },
            Exit::Invalid => break Stop::Invalid,
            Exit::Cr8 { write, gpr: Some(gpr) } => {
                vm.vcpu_mut().cr8_access(write, gpr);
                run.cr8 += 1;
            }
            other => break Stop::Unexpected { exit: other, rip },
        }
    };
    run.ns = time::boot_time_ns().saturating_sub(start);
    /* Nothing enters the guest again: its state as that last exit left it,
     * whole, for a check that fails to show -- and whether it could be read,
     * for a check that reads it (`check_fault`). */
    run.whole = vm.vcpu_mut().read_whole_state();
    run
}

/// A built-in guest: how to make it, how long it may run, and what it has
/// to have done.
struct Spec {
    name: &'static str,
    about: &'static str,
    exceptions: u32,
    budget_ms: u64,
    build: fn(&mut Vm) -> Result<()>,
    /// What was checked, or what was wrong.
    check: fn(&Vm, &Run) -> core::result::Result<String, String>,
}

const GUESTS: &[Spec] = &[
    Spec {
        name: "exits",
        about: "port I/O both ways, and CPUID answered by the host",
        exceptions: ALL_EXCEPTIONS,
        budget_ms: 2000,
        build: build_exits,
        check: check_exits,
    },
    Spec {
        name: "uart",
        about: "an 8250 brought up and written to over port I/O",
        exceptions: ALL_EXCEPTIONS,
        budget_ms: 2000,
        build: build_uart,
        check: check_uart,
    },
    Spec {
        name: "hypercall",
        about: "memory above 4 GiB through its own page table, then every register across a hypercall",
        exceptions: ALL_EXCEPTIONS,
        budget_ms: 2000,
        build: build_hypercall,
        check: check_hypercall,
    },
    Spec {
        name: "fault",
        about: "a write to memory its page table maps and the nested one does not",
        exceptions: ALL_EXCEPTIONS,
        budget_ms: 2000,
        build: build_fault,
        check: check_fault,
    },
    Spec {
        name: "absent",
        about: "a read of a device that is not there answered with all ones, and a write to it stopped",
        exceptions: ALL_EXCEPTIONS,
        budget_ms: 2000,
        build: build_absent,
        check: check_absent,
    },
    Spec {
        name: "mmio",
        about: "a device's registers stored to and loaded from by every form of mov Linux uses, each access decoded and performed",
        exceptions: ALL_EXCEPTIONS,
        budget_ms: 2000,
        build: build_mmio,
        check: check_mmio,
    },
    Spec {
        name: "triple",
        about: "an interrupt with no IDT to take it: a triple fault",
        exceptions: 0,
        budget_ms: 2000,
        build: build_triple,
        check: check_triple,
    },
    Spec {
        name: "refused",
        about: "a VMCB that breaks a rule vmrun checks: CR0.NW without CR0.CD",
        exceptions: ALL_EXCEPTIONS,
        budget_ms: 2000,
        build: build_refused,
        check: check_refused,
    },
    Spec {
        name: "spin",
        about: "cli; jmp $ -- for as long as the host lets it",
        exceptions: ALL_EXCEPTIONS,
        budget_ms: 300,
        build: build_spin,
        check: check_spin,
    },
    Spec {
        name: "tpr",
        about: "CR8 -- the host's task priority register -- written to 15 and read back: the guest's own, not the CPU's",
        exceptions: ALL_EXCEPTIONS,
        budget_ms: 2000,
        build: build_tpr,
        check: check_tpr,
    },
];

/* N rounds of: a read of each of K pages, 4 KiB apart from 0x10000 up,
 * then a CPUID the host answers. With K 0 it is exits back to back and
 * nothing else -- what a round trip through the host costs, and nothing a
 * device model adds; with K pages, each exit is followed by K translations,
 * which a TLB flushed on the way in has to walk again. N goes in at
 * `BENCH_ROUNDS_AT`, K at `BENCH_PAGES_AT`. */
const BENCH_CODE: [u8; 42] = [
    0xBE, 0x00, 0x00, 0x00, 0x00,                   // mov esi, N
    0xBF, 0x00, 0x00, 0x01, 0x00,                   // .round: mov edi, 0x10000
    0xB9, 0x00, 0x00, 0x00, 0x00,                   // mov ecx, K
    0x67, 0xE3, 0x0C,                               // jecxz .exit
    0x8B, 0x07,                                     // .touch: mov eax, [rdi]
    0x81, 0xC7, 0x00, 0x10, 0x00, 0x00,             // add edi, 0x1000
    0xFF, 0xC9,                                     // dec ecx
    0x75, 0xF4,                                     // jnz .touch
    0xB8, 0x00, 0x53, 0x4F, 0x4E,                   // .exit: mov eax, 0x4e4f5300
    0x0F, 0xA2,                                     // cpuid
    0xFF, 0xCE,                                     // dec esi
    0x75, 0xDC,                                     // jnz .round
    0xF4,                                           // hlt
];
const BENCH_ROUNDS_AT: usize = 1;
const BENCH_PAGES_AT: usize = 11;
const BENCH_HLT: u64 = ENTRY + 0x29;
/// Where the pages it reads start, and the most there are: up to the end
/// of its memory.
const BENCH_PAGES_BASE: u64 = 0x10000;
pub const BENCH_MAX_PAGES: u32 = ((MEMORY - BENCH_PAGES_BASE) / kcore::consts::PAGE_SIZE as u64) as u32;
/// Long enough for a million exits under TCG, twice emulated.
const BENCH_BUDGET_MS: u64 = 120_000;

/* N loads of the `mmio` guest's device: each a nested fault whose
 * instruction the host fetches by the guest's paging, decodes and performs --
 * what an MMIO access costs beside a CPUID's round trip. N goes in at
 * `BENCH_ROUNDS_AT`, as for the CPUID loop. */
const BENCH_MMIO_CODE: [u8; 17] = [
    0xBE, 0x00, 0x00, 0x00, 0x00,                   // mov esi, N
    0xBF, 0x00, 0x00, 0xB0, 0xFE,                   // mov edi, 0xfeb00000
    0x8B, 0x07,                                     // .round: mov eax, [rdi]
    0xFF, 0xCE,                                     // dec esi
    0x75, 0xFA,                                     // jnz .round
    0xF4,                                           // hlt
];
const BENCH_MMIO_HLT: u64 = ENTRY + 0x10;

/// What `bench` measured.
pub struct Bench {
    pub exits: u64,
    pub ns: u64,
    /// Time-stamp counter ticks over the same stretch as `ns`.
    pub ticks: u64,
    /// The host's interrupts among the exits.
    pub host: u32,
    pub profile: Option<hvarch::x86::svm::Profile>,
    /// Of the time-stamp counter's ticks, those the host spent performing
    /// the MMIO loads, while profiled: 0 otherwise.
    pub emulate: u64,
}

/// What a VM exit costs on the CPU this runs on: `exits` CPUIDs, each after
/// a read of each of `pages` pages -- with a flush of the whole TLB on every
/// entry when `flush` says so, for what that costs, and each entry timed in
/// its parts when `profile` does -- or, with `mmio`, as many MMIO loads,
/// each decoded and performed. Timed from the first entry to the halt -- or
/// why it did not run to its halt.
pub fn bench(machine: &Machine, exits: u32, pages: u32, flush: bool, profile: bool, mmio: bool)
    -> core::result::Result<Bench, String>
{
    if mmio {
        return bench_mmio(machine, exits, profile);
    }
    if pages > BENCH_MAX_PAGES {
        return Err(alloc::format!("{} pages is more than its {}", pages, BENCH_MAX_PAGES));
    }
    let mut code = BENCH_CODE;
    code[BENCH_ROUNDS_AT..BENCH_ROUNDS_AT + 4].copy_from_slice(&exits.to_le_bytes());
    code[BENCH_PAGES_AT..BENCH_PAGES_AT + 4].copy_from_slice(&pages.to_le_bytes());
    let mut vm = Vm::new(machine, ALL_EXCEPTIONS).map_err(|e| alloc::format!("no VM: {}", e))?;
    board(&mut vm, &code).map_err(|e| alloc::format!("no guest: {}", e))?;
    vm.vcpu_mut().set_flush_always(flush);
    vm.vcpu_mut().set_profile(profile);
    let t0 = hvarch::x86::cpu::rdtsc();
    let r = run(&mut vm, machine, BENCH_BUDGET_MS);
    let ticks = hvarch::x86::cpu::rdtsc().saturating_sub(t0);
    halted_at(&r, BENCH_HLT)?;
    if r.cpuid != exits {
        return Err(alloc::format!("{} CPUID exits of {}", r.cpuid, exits));
    }
    Ok(Bench { exits: u64::from(r.cpuid), ns: r.ns, ticks, host: r.host, profile: vm.vcpu().profile(), emulate: 0 })
}

/// `bench`'s MMIO loop: `exits` loads of the device's first register.
fn bench_mmio(machine: &Machine, exits: u32, profile: bool) -> core::result::Result<Bench, String> {
    let mut code = BENCH_MMIO_CODE;
    code[BENCH_ROUNDS_AT..BENCH_ROUNDS_AT + 4].copy_from_slice(&exits.to_le_bytes());
    let mut vm = Vm::new(machine, ALL_EXCEPTIONS).map_err(|e| alloc::format!("no VM: {}", e))?;
    board(&mut vm, &code).map_err(|e| alloc::format!("no guest: {}", e))?;
    {
        let m = vm.memory_mut();
        m.write_obj(PDPT + MMIO_GIB * 8, &(PD_MMIO | PTE_P_W)).map_err(|e| alloc::format!("no guest: {}", e))?;
        m.write_obj(PD_MMIO + MMIO_PD_INDEX * 8, &((MMIO_DEV & !0x1F_FFFF) | PTE_P_W | PTE_LARGE))
            .map_err(|e| alloc::format!("no guest: {}", e))?;
    }
    vm.vcpu_mut().set_profile(profile);
    let t0 = hvarch::x86::cpu::rdtsc();
    let r = run(&mut vm, machine, BENCH_BUDGET_MS);
    let ticks = hvarch::x86::cpu::rdtsc().saturating_sub(t0);
    halted_at(&r, BENCH_MMIO_HLT)?;
    if r.mmio != exits {
        return Err(alloc::format!("{} MMIO loads performed of {}", r.mmio, exits));
    }
    Ok(Bench {
        exits: u64::from(r.mmio), ns: r.ns, ticks, host: r.host, profile: vm.vcpu().profile(), emulate: r.emulate,
    })
}

/* ---- asid: what the TLB keeps between one guest's entries and another's --
 *
 * The same program in three VMs, each with a marker of its own at 0x10000:
 * it reads the marker, then N times makes an exit and reads it again, and
 * leaves how many reads differed from the first, and the first, for the
 * host. A and B take turns on one CPU, an exit each; C is made once both
 * have gone, with the ASIDs a generation limited to two, so that the one it
 * is given is one A or B had, after the flush that ended their generation.
 * A reused ASID whose flush was missed reads another guest's page -- a page
 * gone back to the host, for C. Under TCG every entry flushes whatever the
 * VMCB asks, so this can only fail on a CPU that keeps translations. */
const ASID_CODE: [u8; 59] = [
    0xBE, 0x00, 0x00, 0x00, 0x00,                   // mov esi, N
    0x44, 0x8B, 0x2C, 0x25, 0x00, 0x00, 0x01, 0x00, // mov r13d, [0x10000]
    0x45, 0x31, 0xE4,                               // xor r12d, r12d
    0xB8, 0x00, 0x53, 0x4F, 0x4E,                   // .round: mov eax, 0x4e4f5300
    0x0F, 0xA2,                                     // cpuid
    0x8B, 0x04, 0x25, 0x00, 0x00, 0x01, 0x00,       // mov eax, [0x10000]
    0x44, 0x39, 0xE8,                               // cmp eax, r13d
    0x74, 0x03,                                     // je .same
    0x41, 0xFF, 0xC4,                               // inc r12d
    0xFF, 0xCE,                                     // .same: dec esi
    0x75, 0xE6,                                     // jnz .round
    0x44, 0x89, 0x24, 0x25, 0x00, 0x70, 0x00, 0x00, // mov [0x7000], r12d
    0x44, 0x89, 0x2C, 0x25, 0x04, 0x70, 0x00, 0x00, // mov [0x7004], r13d
    0xF4,                                           // hlt
];
const ASID_ROUNDS_AT: usize = 1;
const ASID_ROUNDS: u32 = 8;
const ASID_HLT: u64 = ENTRY + 0x3A;
const ASID_MARKER_AT: u64 = 0x10000;
const ASID_MARKERS: [u32; 3] = [0x4141_4141, 0x4242_4242, 0x4343_4343];
const ASID_NAMES: [char; 3] = ['A', 'B', 'C'];
/// ASIDs a generation while it runs: two, so that the third VM ends one.
const ASID_LIMIT: u32 = 2;
const ASID_BUDGET_MS: u64 = 5000;

/// What the several VMs of a check did between them.
#[derive(Default)]
struct Tally {
    cpus: CpuSet,
    cpuid: u32,
    host: u32,
    /// The CPU the extension was not on for, when nothing ran at all.
    not_on: Option<u32>,
}

/// VM `which` of the asid check, onto `vms` (`vm_onto`).
fn asid_vm(machine: &Machine, which: usize, vms: &mut Vec<Vm>) -> core::result::Result<(), String> {
    let mut code = ASID_CODE;
    code[ASID_ROUNDS_AT..ASID_ROUNDS_AT + 4].copy_from_slice(&ASID_ROUNDS.to_le_bytes());
    let vm = vm_onto(machine, ALL_EXCEPTIONS, vms)?;
    board(vm, &code).map_err(|e| alloc::format!("no guest: {}", e))?;
    vm.memory_mut().write_obj(ASID_MARKER_AT, &ASID_MARKERS[which])
        .map_err(|e| alloc::format!("no marker: {}", e))?;
    Ok(())
}

/// A VM made onto the end of `vms`, and kept there: a `Vm` is some 4 KiB,
/// and a runner that held its VMs by value -- and the `Result`s they came
/// through -- had 16 KiB of frame, beneath which `Vm::new`'s own is.
fn vm_onto<'a>(machine: &Machine, exceptions: u32, vms: &'a mut Vec<Vm>) -> core::result::Result<&'a mut Vm, String> {
    vms.try_reserve(1).map_err(|_| String::from("no VM: out of memory"))?;
    vms.push(Vm::new(machine, exceptions).map_err(|e| alloc::format!("no VM: {}", e))?);
    vms.last_mut().ok_or_else(|| String::from("no VM"))
}

/// Into `vm` until its next CPUID, which is answered, or its halt: true
/// once it has halted.
fn asid_step(vm: &mut Vm, machine: &Machine, tally: &mut Tally, deadline: u64)
    -> core::result::Result<bool, String>
{
    loop {
        if time::boot_time_ns() >= deadline {
            return Err(String::from("it ran out of time"));
        }
        let (exit, cpu) = match vm.enter(machine, None) {
            Ok(entered) => entered,
            Err(Refusal::NotOn(cpu)) if tally.cpus.is_empty() => {
                tally.not_on = Some(cpu);
                return Err(String::from("not run"));
            }
            Err(refusal) => return Err(alloc::format!("not entered: {:?}", refusal)),
        };
        tally.cpus |= CpuSet::one(cpu as usize);
        match exit {
            Exit::Host => tally.host += 1,
            Exit::Cpuid => {
                vm.vcpu_mut().skip_cpuid();
                tally.cpuid += 1;
                return Ok(false);
            }
            Exit::Hlt if vm.vcpu().save().rip == ASID_HLT => return Ok(true),
            other => {
                return Err(alloc::format!("an exit with no answer here: {:?} at {:#x}", other, vm.vcpu().save().rip));
            }
        }
    }
}

/// What VM `which` found at its marker, every time.
fn asid_found(vm: &Vm, which: usize) -> core::result::Result<(), String> {
    let differed: u32 = read(vm, RESULTS)?;
    let first: u32 = read(vm, RESULTS + 4)?;
    if first != ASID_MARKERS[which] {
        return Err(alloc::format!("vm {} read {:#x} at its marker, not its own {:#x}: another guest's page, through a translation its ASID should not have had",
                                  ASID_NAMES[which], first, ASID_MARKERS[which]));
    }
    if differed != 0 {
        return Err(alloc::format!("vm {} read something else at its marker {} times of {}", ASID_NAMES[which], differed, ASID_ROUNDS));
    }
    Ok(())
}

fn asid_check(machine: &Machine, tally: &mut Tally) -> core::result::Result<String, String> {
    let deadline = time::boot_time_ns() + ASID_BUDGET_MS * kcore::consts::NS_PER_MS;
    let _limit = hvarch::x86::svm::AsidLimit::new(ASID_LIMIT);
    let (cpu, before) = hvarch::x86::svm::asid_generation().ok_or_else(|| String::from("no ASIDs on this CPU"))?;

    let mut vms = Vec::new();
    asid_vm(machine, 0, &mut vms)?;
    asid_vm(machine, 1, &mut vms)?;
    let [a, b] = &mut vms[..] else { return Err(String::from("not two VMs")) };
    let (mut a_done, mut b_done) = (false, false);
    while !(a_done && b_done) {
        if !a_done {
            a_done = asid_step(a, machine, tally, deadline)?;
        }
        if !b_done {
            b_done = asid_step(b, machine, tally, deadline)?;
        }
    }
    asid_found(a, 0)?;
    asid_found(b, 1)?;
    let had = [a.vcpu().asid(), b.vcpu().asid()];
    vms.clear();

    asid_vm(machine, 2, &mut vms)?;
    let [c] = &mut vms[..] else { return Err(String::from("not one VM")) };
    while !asid_step(c, machine, tally, deadline)? {}
    asid_found(c, 2)?;
    let given = c.vcpu().asid();

    /* VT-x's ASID is the VPID, held for a guest's life and given back at its
     * end, the lowest free one taken next: C's is A's or B's, and what the
     * first entry's INVVPID is for is exactly what a reused ASID's flush is
     * for on the AMD side. The generation machinery below is AMD's. */
    if machine.ext() == Ok(hvarch::Ext::Vmx) {
        return match (had, given) {
            (_, None) => Ok(String::from("each of three VMs read its own page through its own EPT; this CPU has no VPIDs, so every transition flushes")),
            ([Some(a), Some(b)], Some(c)) if c == a || c == b => Ok(alloc::format!(
                "vm C was given VPID {}, which vm {} had, and read its own too", c, if c == a { "A" } else { "B" })),
            (had, Some(c)) => Err(alloc::format!("vm C was given VPID {}, which neither A ({:?}) nor B ({:?}) had", c, had[0], had[1])),
        };
    }

    let (cpu_after, after) = hvarch::x86::svm::asid_generation().ok_or_else(|| String::from("no ASIDs on this CPU"))?;
    if tally.cpus != CpuSet::one(cpu as usize) || cpu_after != cpu {
        return Err(alloc::format!("they ran on cpus {:#x}, the ASIDs' generations read on cpu {} and {}: not one CPU, \
                                   whose generations are what is checked", tally.cpus, cpu, cpu_after));
    }
    if after == before {
        return Err(alloc::format!("with {} ASIDs a generation, three VMs ended none", ASID_LIMIT));
    }
    let whose = match given {
        Some(n) if Some(n) == had[0] => "vm A",
        Some(n) if Some(n) == had[1] => "vm B",
        _ => return Err(alloc::format!("vm C was given ASID {:?}, which neither A ({:?}) nor B ({:?}) had", given, had[0], had[1])),
    };
    Ok(alloc::format!("A and B each read their own page taking turns; vm C was given ASID {}, which {} had, after {} generation(s) ended, and read its own too",
                      given.unwrap_or(0), whose, after - before))
}

fn run_asid(machine: &Machine) -> Several {
    let start = time::boot_time_ns();
    let mut tally = Tally::default();
    let verdict = asid_check(machine, &mut tally);
    Several { tally, ns: time::boot_time_ns().saturating_sub(start), verdict }
}

/// A check that takes more than one VM: made, run and judged by `run`.
struct SeveralSpec {
    name: &'static str,
    about: &'static str,
    run: fn(&Machine) -> Several,
}

/// What such a check did.
struct Several {
    tally: Tally,
    ns: u64,
    verdict: core::result::Result<String, String>,
}

const SEVERAL: &[SeveralSpec] = &[
    SeveralSpec {
        name: "asid",
        about: "three VMs on one CPU, and none reads another's page through the TLB",
        run: run_asid,
    },
];

#[inline(never)]
fn run_several(machine: &Machine, spec: &SeveralSpec, out: &mut dyn Write) -> bool {
    let _ = writeln!(out, "hv: guest {} -- {}", spec.name, spec.about);
    let s = (spec.run)(machine);
    if let Some(cpu) = s.tally.not_on {
        let _ = writeln!(out, "hv: guest {} not run -- the extension is not on for cpu {}: hv on first",
                         spec.name, cpu);
        return false;
    }
    let _ = write!(out, "  ran on     cpu");
    for cpu in 0..kcore::consts::MAX_CPUS as u32 {
        if !(s.tally.cpus & (CpuSet::one(cpu as usize))).is_empty() {
            let _ = write!(out, " {}", cpu);
        }
    }
    let _ = writeln!(out, "{}, {} us", if s.tally.cpus.is_empty() { " none" } else { "" }, s.ns / kcore::consts::NS_PER_US);
    let _ = writeln!(out, "  exits      {} cpuid, {} host interrupt", s.tally.cpuid, s.tally.host);
    match s.verdict {
        Ok(checked) => {
            let _ = writeln!(out, "  checked    {}", checked);
            let _ = writeln!(out, "hv: guest {} ok", spec.name);
            true
        }
        Err(why) => {
            let _ = writeln!(out, "hv: guest {} FAILED -- {}", spec.name, why);
            false
        }
    }
}

/// The names of the built-in guests, for a command's help.
pub fn names() -> impl Iterator<Item = &'static str> {
    GUESTS.iter().map(|g| g.name).chain(SEVERAL.iter().map(|g| g.name))
        .chain([SMP_NAME, POSTED_NAME, IOAPIC_NAME, APICV_NAME, PVEOI_NAME, KGS_NAME, CACHE_NAME, DEBUG_NAME, INSTR_NAME,
                CR4_NAME,
                MSR_NAME, DR_NAME, AVX_NAME, TSCAUX_NAME, SPEC_NAME, PKRU_NAME, SPLITLOCK_NAME]
            .into_iter())
}

/// Run the built-in guest `name` on the CPU this is called on -- and, for a
/// guest of more than one CPU, its others on tasks of their own, on other
/// CPUs the extension is on for -- and say what it did. `None` when there is
/// no such guest; otherwise whether it did what it was told.
///
/// Each guest's runner is a frame of its own (`#[inline(never)]`), there
/// only while that guest runs, and keeps its vCPUs and VMs on the heap
/// (`second_cpu`, `vm_onto`): inlined here, the runners' frames came to
/// 17.6 KiB under every guest, and with the `asid` guest's -- its VMs made
/// beneath them -- to 57 KiB of the task's 64, one more runner's frame
/// taking the task off the end of its stack.
pub fn run_one(machine: &Arc<Machine>, name: &str, out: &mut dyn Write) -> Option<bool> {
    if name == SMP_NAME {
        return Some(run_smp(machine, &SMP_GUEST, out));
    }
    if name == POSTED_NAME {
        return Some(run_smp(machine, &POSTED_GUEST, out));
    }
    if name == IOAPIC_NAME {
        return Some(run_ioapic(machine, &IOAPIC_GUEST, out));
    }
    if name == APICV_NAME {
        return Some(run_ioapic(machine, &APICV_GUEST, out));
    }
    if name == PVEOI_NAME {
        return Some(run_ioapic(machine, &PVEOI_GUEST, out));
    }
    if name == KGS_NAME {
        return Some(run_smp(machine, &KGS_GUEST, out));
    }
    if name == CACHE_NAME {
        return Some(run_ioapic(machine, &CACHE_GUEST, out));
    }
    if name == DEBUG_NAME {
        return Some(run_one_cpu(machine, &DEBUG_GUEST, out));
    }
    if name == INSTR_NAME {
        return Some(run_one_cpu(machine, &INSTR_GUEST, out));
    }
    if name == SPLITLOCK_NAME {
        return Some(run_one_cpu(machine, &SPLITLOCK_GUEST, out));
    }
    if name == CR4_NAME {
        return Some(run_cr4(machine, out));
    }
    if name == MSR_NAME {
        return Some(run_msr(machine, out));
    }
    if name == DR_NAME {
        return Some(run_dr(machine, out));
    }
    if name == AVX_NAME {
        return Some(run_avx(machine, out));
    }
    if name == TSCAUX_NAME {
        return Some(run_tscaux(machine, out));
    }
    if name == SPEC_NAME {
        return Some(run_spec_guest(machine, out));
    }
    if name == PKRU_NAME {
        return Some(run_pkru(machine, out));
    }
    if let Some(spec) = SEVERAL.iter().find(|g| g.name == name) {
        return Some(run_several(machine, spec, out));
    }
    let spec = GUESTS.iter().find(|g| g.name == name)?;
    Some(run_spec(machine, spec, out))
}

#[inline(never)]
fn run_spec(machine: &Machine, spec: &Spec, out: &mut dyn Write) -> bool {
    let _ = writeln!(out, "hv: guest {} -- {}", spec.name, spec.about);
    let mut vms = Vec::new();
    let made = vm_onto(machine, spec.exceptions, &mut vms)
        .and_then(|vm| (spec.build)(vm).map(|_| vm).map_err(|e| alloc::format!("{}", e)));
    let vm = match made {
        Ok(vm) => vm,
        Err(e) => {
            let _ = writeln!(out, "hv: guest {} FAILED -- could not be made: {}", spec.name, e);
            return false;
        }
    };

    let r = run(vm, machine, spec.budget_ms);
    if let (Stop::Refused(Refusal::NotOn(cpu)), CpuSet::EMPTY) = (r.stop, r.cpus) {
        /* Not a finding about the guest: nothing ran. */
        let _ = writeln!(out, "hv: guest {} not run -- the extension is not on for cpu {}: hv on first",
                         spec.name, cpu);
        return false;
    }
    let _ = write!(out, "  ran on     cpu");
    for cpu in 0..kcore::consts::MAX_CPUS as u32 {
        if !(r.cpus & (CpuSet::one(cpu as usize))).is_empty() {
            let _ = write!(out, " {}", cpu);
        }
    }
    let _ = writeln!(out, "{}, {} us", if r.cpus.is_empty() { " none" } else { "" }, r.ns / kcore::consts::NS_PER_US);
    if !r.said.is_empty() {
        let _ = writeln!(out, "  said       \"{}\"", r.said);
    }
    let _ = writeln!(out, "  exits      {} port in, {} port out, {} cpuid, {} hypercall, {} host interrupt",
                     r.port_in, r.port_out, r.cpuid, r.hypercall, r.host);
    let _ = write!(out, "  stopped    ");
    let _ = describe(&r.stop, spec.budget_ms, out);
    let _ = writeln!(out);

    match (spec.check)(vm, &r) {
        Ok(checked) => {
            if !checked.is_empty() {
                let _ = writeln!(out, "  checked    {}", checked);
            }
            let _ = writeln!(out, "hv: guest {} ok", spec.name);
            true
        }
        Err(why) => {
            let _ = writeln!(out, "hv: guest {} FAILED -- {}", spec.name, why);
            let _ = vm.vcpu().dump(out);
            false
        }
    }
}

/* The smp guest: two CPUs, the first put in long mode at `ENTRY` on the
 * guests' machine (`board`'s tables, and a 32-bit code segment beside
 * them), the second waiting for a start-up IPI, as every CPU but the first
 * of a PC does. The first gives itself an IDT, sends the second INIT and two
 * start-up IPIs for `SMP_AP_AT` -- the MP protocol's sequence, as Linux sends
 * it -- and halts until the second's IPI comes; then sets its APIC timer
 * running, one-shot, and halts until that interrupts it. The second comes up
 * in real mode there, loads the GDT, turns on protected mode and then
 * paging with EFER.LME -- long mode, over the first's page table -- and says
 * who it is and sends its IPI. Each writes what its x2APIC and CPUID call
 * it, and each ends halted with interrupts off: when both are, the guest has
 * stopped, which is how it is found to be done. Each program is the output
 * of `nasm -f bin`, `bits 64` and `org 0x8000` for the first, `bits 16` to
 * `bits 64` and `org 0x9000` for the second. */
const SMP_NAME: &str = "smp";
const SMP_ABOUT: &str = "two CPUs: the first starts the second -- INIT and a start-up IPI, into real mode -- \
                         which climbs to long mode and sends it an IPI; then its APIC timer";

const SMP_BSP_CODE: &[u8] = &[
    0xB9, 0x02, 0x08, 0x00, 0x00,                           // mov ecx, 0x802 ; x2APIC ID
    0x0F, 0x32,                                             // rdmsr
    0x89, 0x04, 0x25, 0x00, 0x70, 0x00, 0x00,               // mov [0x7000], eax
    0xB8, 0x01, 0x00, 0x00, 0x00,                           // mov eax, 1
    0x0F, 0xA2,                                             // cpuid
    0xC1, 0xEB, 0x18,                                       // shr ebx, 24 ; CPUID's initial APIC ID
    0x89, 0x1C, 0x25, 0x04, 0x70, 0x00, 0x00,               // mov [0x7004], ebx
    0x48, 0x8D, 0x05, 0xC6, 0x00, 0x00, 0x00,               // lea rax, [rel ipi] ; gate 0x40: the AP's IPI
    0xBF, 0x00, 0x64, 0x00, 0x00,                           // mov edi, 0x6400
    0xE8, 0x96, 0x00, 0x00, 0x00,                           // call gate
    0x48, 0x8D, 0x05, 0xC2, 0x00, 0x00, 0x00,               // lea rax, [rel tick] ; gate 0x41: the APIC timer
    0xBF, 0x10, 0x64, 0x00, 0x00,                           // mov edi, 0x6410
    0xE8, 0x85, 0x00, 0x00, 0x00,                           // call gate
    0x0F, 0x01, 0x1D, 0xCF, 0x00, 0x00, 0x00,               // lidt [rel idtr]
    0xB9, 0x30, 0x08, 0x00, 0x00,                           // mov ecx, 0x830 ; ICR, to APIC ID 1
    0xBA, 0x01, 0x00, 0x00, 0x00,                           // mov edx, 1
    0xB8, 0x00, 0x45, 0x00, 0x00,                           // mov eax, 0x4500 ; INIT, asserted
    0x0F, 0x30,                                             // wrmsr
    0xB8, 0x00, 0x85, 0x00, 0x00,                           // mov eax, 0x8500 ; INIT, de-asserted
    0x0F, 0x30,                                             // wrmsr
    0xB8, 0x09, 0x06, 0x00, 0x00,                           // mov eax, 0x0609 ; start-up at 0x9000
    0x0F, 0x30,                                             // wrmsr
    0x0F, 0x30,                                             // wrmsr ; and again, as the MP protocol has it
    0xFB,                                                   // .ipi: sti
    0xF4,                                                   // hlt
    0xFA,                                                   // cli
    0x83, 0x3C, 0x25, 0x10, 0x70, 0x00, 0x00, 0x00,         // cmp dword [0x7010], 0
    0x74, 0xF3,                                             // je .ipi
    0xB9, 0x3E, 0x08, 0x00, 0x00,                           // mov ecx, 0x83e ; timer divide: by 1
    0x31, 0xD2,                                             // xor edx, edx
    0xB8, 0x0B, 0x00, 0x00, 0x00,                           // mov eax, 0xb
    0x0F, 0x30,                                             // wrmsr
    0xB9, 0x32, 0x08, 0x00, 0x00,                           // mov ecx, 0x832 ; LVT timer: one-shot, vector 0x41
    0xB8, 0x41, 0x00, 0x00, 0x00,                           // mov eax, 0x41
    0x0F, 0x30,                                             // wrmsr
    0xB9, 0x38, 0x08, 0x00, 0x00,                           // mov ecx, 0x838 ; initial count: 2 ms at 1 GHz
    0xB8, 0x80, 0x84, 0x1E, 0x00,                           // mov eax, 2000000
    0x0F, 0x30,                                             // wrmsr
    0xFB,                                                   // .tick: sti
    0xF4,                                                   // hlt
    0xFA,                                                   // cli
    0x83, 0x3C, 0x25, 0x14, 0x70, 0x00, 0x00, 0x00,         // cmp dword [0x7014], 0
    0x74, 0xF3,                                             // je .tick
    0xB9, 0x39, 0x08, 0x00, 0x00,                           // mov ecx, 0x839 ; current count: run out
    0x0F, 0x32,                                             // rdmsr
    0x89, 0x04, 0x25, 0x18, 0x70, 0x00, 0x00,               // mov [0x7018], eax
    0xC7, 0x04, 0x25, 0x0C, 0x70, 0x00, 0x00, 0x42, 0x53, 0x50, 0x30,// mov dword [0x700c], 0x30505342 ; 'BSP0'
    0xFA,                                                   // .dead: cli
    0xF4,                                                   // hlt
    0xEB, 0xFC,                                             // jmp .dead
    0x66, 0x89, 0x07,                                       // gate: mov [rdi], ax ; an interrupt gate for the handler at rax
    0x66, 0xC7, 0x47, 0x02, 0x08, 0x00,                     // mov word [rdi + 2], 0x08
    0x66, 0xC7, 0x47, 0x04, 0x00, 0x8E,                     // mov word [rdi + 4], 0x8e00
    0x48, 0xC1, 0xE8, 0x10,                                 // shr rax, 16
    0x66, 0x89, 0x47, 0x06,                                 // mov [rdi + 6], ax
    0x48, 0xC1, 0xE8, 0x10,                                 // shr rax, 16
    0x89, 0x47, 0x08,                                       // mov [rdi + 8], eax
    0xC7, 0x47, 0x0C, 0x00, 0x00, 0x00, 0x00,               // mov dword [rdi + 12], 0
    0xC3,                                                   // ret
    0xC7, 0x04, 0x25, 0x10, 0x70, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00,// ipi: mov dword [0x7010], 1
    0xEB, 0x0B,                                             // jmp eoi
    0xC7, 0x04, 0x25, 0x14, 0x70, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00,// tick: mov dword [0x7014], 1
    0x50,                                                   // eoi: push rax
    0x51,                                                   // push rcx
    0x52,                                                   // push rdx
    0xB9, 0x0B, 0x08, 0x00, 0x00,                           // mov ecx, 0x80b ; EOI
    0x31, 0xC0,                                             // xor eax, eax
    0x31, 0xD2,                                             // xor edx, edx
    0x0F, 0x30,                                             // wrmsr
    0x5A,                                                   // pop rdx
    0x59,                                                   // pop rcx
    0x58,                                                   // pop rax
    0x48, 0xCF,                                             // iretq
    0x1F, 0x04,                                             // idtr: dw 0x42 * 16 - 1
    0x00, 0x60, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,         // dq 0x6000
];

const SMP_AP_CODE: &[u8] = &[
    0xFA,                                                   // cli
    0x31, 0xC0,                                             // xor ax, ax
    0x8E, 0xD8,                                             // mov ds, ax
    0x66, 0x0F, 0x01, 0x16, 0x97, 0x90,                     // o32 lgdt [gdtr]
    0x0F, 0x20, 0xC0,                                       // mov eax, cr0
    0x0C, 0x01,                                             // or al, 1 ; PE
    0x0F, 0x22, 0xC0,                                       // mov cr0, eax
    0x66, 0xEA, 0x1B, 0x90, 0x00, 0x00, 0x28, 0x00,         // jmp dword 0x28:ap32
    0x66, 0xB8, 0x10, 0x00,                                 // mov ax, 0x10
    0x8E, 0xD8,                                             // mov ds, ax
    0x8E, 0xC0,                                             // mov es, ax
    0x8E, 0xD0,                                             // mov ss, ax
    0x0F, 0x20, 0xE0,                                       // mov eax, cr4
    0x83, 0xC8, 0x20,                                       // or eax, 0x20 ; PAE
    0x0F, 0x22, 0xE0,                                       // mov cr4, eax
    0xB8, 0x00, 0x20, 0x00, 0x00,                           // mov eax, 0x2000 ; the BSP's PML4
    0x0F, 0x22, 0xD8,                                       // mov cr3, eax
    0xB9, 0x80, 0x00, 0x00, 0xC0,                           // mov ecx, 0xc0000080 ; EFER.LME
    0x0F, 0x32,                                             // rdmsr
    0x0D, 0x00, 0x01, 0x00, 0x00,                           // or eax, 0x100
    0x0F, 0x30,                                             // wrmsr
    0x0F, 0x20, 0xC0,                                       // mov eax, cr0
    0x0D, 0x00, 0x00, 0x00, 0x80,                           // or eax, 0x80000000 ; PG: long mode
    0x0F, 0x22, 0xC0,                                       // mov cr0, eax
    0xEA, 0x56, 0x90, 0x00, 0x00, 0x08, 0x00,               // jmp 0x08:ap64
    0xBC, 0x00, 0xE0, 0x00, 0x00,                           // mov rsp, 0xe000
    0xB9, 0x02, 0x08, 0x00, 0x00,                           // mov ecx, 0x802 ; x2APIC ID
    0x0F, 0x32,                                             // rdmsr
    0x89, 0x04, 0x25, 0x00, 0x71, 0x00, 0x00,               // mov [0x7100], eax
    0xB8, 0x01, 0x00, 0x00, 0x00,                           // mov eax, 1
    0x0F, 0xA2,                                             // cpuid
    0xC1, 0xEB, 0x18,                                       // shr ebx, 24
    0x89, 0x1C, 0x25, 0x04, 0x71, 0x00, 0x00,               // mov [0x7104], ebx
    0xC7, 0x04, 0x25, 0x08, 0x71, 0x00, 0x00, 0x41, 0x50, 0x36, 0x34,// mov dword [0x7108], 0x34365041 ; 'AP64'
    0xB9, 0x30, 0x08, 0x00, 0x00,                           // mov ecx, 0x830 ; an IPI to APIC ID 0, vector 0x40
    0x31, 0xD2,                                             // xor edx, edx
    0xB8, 0x40, 0x00, 0x00, 0x00,                           // mov eax, 0x40
    0x0F, 0x30,                                             // wrmsr
    0xFA,                                                   // .dead: cli
    0xF4,                                                   // hlt
    0xEB, 0xFC,                                             // jmp .dead
    0x2F, 0x00,                                             // gdtr: dw 6 * 8 - 1
    0x00, 0x10, 0x00, 0x00,                                 // dd 0x1000
];

/// Where the second CPU starts: the page of the start-up IPI's vector,
/// 0x09 -- which `SMP_BSP_CODE` sends.
const SMP_AP_AT: u64 = 0x9000;
/// The 32-bit flat code segment the second CPU goes through on its way to
/// long mode, at selector 0x28: after `board`'s null, code, data and TSS.
const GDT_CODE32: u64 = 0x00CF_9B00_0000_FFFF;
const SMP_GDT_ENTRIES: u64 = GDT_ENTRIES + 1;
/* What each CPU leaves at `RESULTS`: the first its x2APIC ID and CPUID's
 * APIC ID at +0 and +4, 'BSP0' at +0xC once done, 1 at +0x10 when the
 * second's IPI came and at +0x14 when its timer ran out, and the timer's
 * count after at +0x18; the second the same two IDs at +0x100 and +0x104,
 * and 'AP64' at +0x108 once in long mode. */
const SMP_BSP_ID: u64 = RESULTS;
const SMP_BSP_CPUID: u64 = RESULTS + 0x4;
const SMP_BSP_DONE: u64 = RESULTS + 0xC;
const SMP_IPI: u64 = RESULTS + 0x10;
const SMP_TICK: u64 = RESULTS + 0x14;
const SMP_COUNT: u64 = RESULTS + 0x18;
const SMP_AP_ID: u64 = RESULTS + 0x100;
const SMP_AP_CPUID: u64 = RESULTS + 0x104;
const SMP_AP_DONE: u64 = RESULTS + 0x108;
const SMP_BSP_MARK: u32 = u32::from_le_bytes(*b"BSP0");
const SMP_AP_MARK: u32 = u32::from_le_bytes(*b"AP64");
/// IPIs the first CPU sends: INIT, its de-assert, and two start-up IPIs.
const SMP_BSP_IPIS: u64 = 4;
const SMP_BUDGET_MS: u64 = 10_000;

/// The host a built-in guest's CPUs run under: no console input, nothing
/// said, never a stop but its own.
struct Quiet;

impl Host for Quiet {
    fn output(&self, _byte: u8) {}
    fn input(&self, _at_prompt: bool) -> Option<u8> {
        None
    }
    fn stop_requested(&self) -> bool {
        false
    }
}

/// The second CPU of the smp guest, on a task of its own: in a vector of
/// its own, where `LinuxGuest::new` put it (`second_cpu`).
struct SmpAp {
    guest: Arc<LinuxGuest>,
    cpus: Vec<GuestCpu>,
    machine: Arc<Machine>,
    deadline: u64,
    counts: Arc<kcore::sync::Mutex<Counts>>,
}

fn smp_ap(run: SmpAp) {
    let SmpAp { guest, mut cpus, machine, deadline, counts } = run;
    if let Some(cpu) = cpus.first_mut() {
        *counts.lock() = guest.run(cpu, &machine, deadline, &Quiet);
    }
    /* Its CPU goes in this task, before the guest: under VT-x the VMCS is
     * cleared off its host CPU from task context. */
    drop(cpus);
}

/// A guest's CPUs past its first, out of `cpus` into a vector of their own
/// -- for a task of their own -- moved as they lie, from one heap buffer to
/// the other: a `GuestCpu` is some 4.8 KiB, and the runners held four to
/// six of them by value -- popped, moved into a task's context, moved again
/// -- 22 to 29 KiB of frame, of the 60 KiB a task's stack has. None for a
/// guest of one CPU, and with no memory for the vector.
fn second_cpu(cpus: &mut Vec<GuestCpu>) -> Option<Vec<GuestCpu>> {
    let rest = cpus.len().checked_sub(1).filter(|&n| n > 0)?;
    let mut second = Vec::new();
    second.try_reserve_exact(rest).ok()?;
    second.extend(cpus.drain(1..));
    Some(second)
}

/// The guests' machine for the smp guest: `board`'s tables in memory it
/// already has -- the guest's, made with it -- the 32-bit code segment
/// beside them, both CPUs' code, and the first CPU in long mode at `ENTRY`.
fn smp_board(m: &GuestMemory, bsp: &mut GuestCpu, bsp_code: &[u8], ap_code: &[u8]) -> Result<()> {
    let tss_low = TSS_LIMIT | (TSS & 0xFF_FFFF) << 16 | TSS_BUSY_PRESENT << 40 | (TSS >> 24 & 0xFF) << 56;
    let tss_high = TSS >> 32;
    for (i, entry) in [0, GDT_CODE64, GDT_DATA, tss_low, tss_high, GDT_CODE32].iter().enumerate() {
        m.write_obj(GDT + i as u64 * 8, entry)?;
    }
    m.write_obj(PML4, &(PDPT | PTE_P_W))?;
    m.write_obj(PDPT, &(PD_LOW | PTE_P_W))?;
    m.write_obj(PD_LOW, &(PTE_P_W | PTE_LARGE))?;
    m.write(ENTRY, bsp_code)?;
    m.write(SMP_AP_AT, ap_code)?;
    bsp.backend_mut().long_mode(&LongMode {
        entry: ENTRY,
        stack: STACK,
        cr3: PML4,
        gdt: GDT,
        gdt_limit: (SMP_GDT_ENTRIES * 8 - 1) as u16,
        idt_limit: NO_IDT,
        code_selector: 0x08,
        data_selector: 0x10,
        tss_selector: 0x18,
        tss: TSS,
    });
    Ok(())
}

/// A guest of the smp guest's machine (`smp_board`): two CPUs, the first in
/// long mode at `ENTRY` running `bsp`, the second waiting for a start-up
/// IPI with `ap` at `SMP_AP_AT`; whether its interrupts are the CPU's to
/// deliver where it can (`LinuxGuest::set_apicv`); and what it has to have
/// done -- by its memory, how it stopped, what each CPU counted, the guest's
/// posted-interrupt counts, and whether its first CPU took its interrupts
/// posted.
struct SmpGuest {
    name: &'static str,
    about: &'static str,
    bsp: &'static [u8],
    ap: &'static [u8],
    apicv: bool,
    check: fn(&GuestMemory, &Stopped, &[Counts; 2], (u64, u64), bool) -> core::result::Result<String, String>,
}

const SMP_GUEST: SmpGuest =
    SmpGuest { name: SMP_NAME, about: SMP_ABOUT, bsp: SMP_BSP_CODE, ap: SMP_AP_CODE, apicv: false, check: check_smp };

/// Run a guest of the smp guest's machine: its first CPU on this task, its
/// second on a task of its own on another CPU the extension is on for --
/// this one, when it is on for no other.
#[inline(never)]
fn run_smp(machine: &Arc<Machine>, spec: &SmpGuest, out: &mut dyn Write) -> bool {
    let _ = writeln!(out, "hv: guest {} -- {}", spec.name, spec.about);
    let fail = |out: &mut dyn Write, why: &str| {
        let _ = writeln!(out, "hv: guest {} FAILED -- {}", spec.name, why);
        false
    };
    let Some(doorbells) = Doorbells::new(2) else { return fail(out, "out of memory") };
    let (mut guest, mut cpus) = match LinuxGuest::new(machine, MEMORY, false, 2, Arc::new(doorbells), true, false) {
        Ok(made) => made,
        Err(e) => return fail(out, &alloc::format!("could not be made: {}", e)),
    };
    let Some(mut ap) = second_cpu(&mut cpus) else { return fail(out, "no second CPU") };
    let Some(bsp) = cpus.first_mut() else { return fail(out, "no first CPU") };
    /* Before the AP's first SIPI, even before VT-x has made its VMCS
     * current, a pause must give registers that restore can load. */
    let Some(cpu) = ap.first_mut() else { return fail(out, "no second CPU") };
    let v = cpu.backend_mut();
    if let Err(e) = v.save_regs().and_then(|regs| v.restore_regs(&regs)) {
        return fail(out, &alloc::format!("saving and restoring the waiting AP failed: {}", e.0));
    }
    if let Err(e) = smp_board(guest.memory(), &mut *bsp, spec.bsp, spec.ap) {
        return fail(out, &alloc::format!("could not be made: {}", e));
    }
    guest.set_apicv(spec.apicv);
    let posted = spec.apicv && bsp.backend_mut().posted_capable();
    let guest = Arc::new(guest);
    let Some(ap_counts) = kcore::sync::Mutex::new(Counts::default()) else { return fail(out, "out of memory") };
    let ap_counts = Arc::new(ap_counts);

    let here = kcore::cpu::id();
    let enabled = machine.enabled_mask();
    let ap_cpu = enabled.iter().find(|&c| c != here).unwrap_or(here);
    let start = time::boot_time_ns();
    let deadline = start.saturating_add(SMP_BUDGET_MS * kcore::consts::NS_PER_MS);
    let run = SmpAp { guest: guest.clone(), cpus: ap, machine: machine.clone(), deadline, counts: ap_counts.clone() };
    let Some(task) = kcore::task::spawn_on_with("hv/2cpu/cpu1", CpuSet::one(ap_cpu as usize), run, smp_ap) else {
        return fail(out, "no task for its second CPU");
    };
    let bsp_counts = guest.run(&mut *bsp, machine, deadline, &Quiet);
    drop(task);
    drop(cpus);
    let ns = time::boot_time_ns().saturating_sub(start);
    let counts = [bsp_counts, *ap_counts.lock()];
    let stopped = guest.take_stopped()
        .unwrap_or(Stopped { stop: GuestStop::Requested, cpu: 0, dump: String::new() });

    let states = guest.cpu_states();
    if let GuestStop::Refused(Refusal::NotOn(cpu)) = stopped.stop {
        let _ = writeln!(out, "hv: guest {} not run -- the extension is not on for cpu {}: hv on first", spec.name, cpu);
        return false;
    }
    let _ = write!(out, "  ran on     cpu");
    for (i, (_, host)) in states.iter().enumerate() {
        match host {
            Some(h) => { let _ = write!(out, " {}{}", h, if i == 0 { " and" } else { "" }); }
            None => { let _ = write!(out, " (cpu {} never entered)", i); }
        }
    }
    let _ = writeln!(out, ", {} us", ns / kcore::consts::NS_PER_US);
    let _ = writeln!(out, "  exits      cpu 0: {} ({} wrmsr, {} hlt, {} apic irq); cpu 1: {} ({} wrmsr, {} hlt)",
                     counts[0].exits, counts[0].msr_write, counts[0].hlt, counts[0].apic,
                     counts[1].exits, counts[1].msr_write, counts[1].hlt);
    let posted_stats = guest.posted_stats();
    if posted_stats.0 != 0 {
        let _ = writeln!(out, "  posted     {} interrupts posted for a CPU to take in its guest, {} with a notification",
                         posted_stats.0, posted_stats.1);
    }
    let mut says = String::new();
    let _ = describe_stop(&stopped.stop, 2, SMP_BUDGET_MS, &mut says);
    let _ = writeln!(out, "  stopped    {}", says);

    match (spec.check)(guest.memory(), &stopped, &counts, posted_stats, posted) {
        Ok(checked) => {
            let _ = writeln!(out, "  checked    {}", checked);
            let _ = writeln!(out, "hv: guest {} ok", spec.name);
            true
        }
        Err(why) => {
            let _ = writeln!(out, "hv: guest {} FAILED -- {}", spec.name, why);
            let _ = writeln!(out, "  cpu {} as it stopped:", stopped.cpu);
            let _ = out.write_str(&stopped.dump);
            false
        }
    }
}

/// How a guest of the Linux runtime with `cpus` CPUs, let run for
/// `budget_ms`, stopped, in a line.
fn describe_stop(stop: &GuestStop, cpus: usize, budget_ms: u64, out: &mut dyn Write) -> core::fmt::Result {
    match *stop {
        GuestStop::Halted { rip } if cpus == 1 => write!(out, "its CPU halted with interrupts off at {:#x}", rip),
        GuestStop::Halted { rip } if cpus == 2 => {
            write!(out, "both CPUs halted with interrupts off, the last at {:#x}", rip)
        }
        GuestStop::Halted { rip } => {
            write!(out, "all {} CPUs halted with interrupts off, the last at {:#x}", cpus, rip)
        }
        GuestStop::Budget => write!(out, "by the host, its {} ms up", budget_ms),
        other => write!(out, "{:?}", other),
    }
}

fn check_smp(m: &GuestMemory, stopped: &Stopped, counts: &[Counts; 2], _posted: (u64, u64), _by_cpu: bool)
    -> core::result::Result<String, String>
{
    if !matches!(stopped.stop, GuestStop::Halted { .. }) {
        return Err(String::from("it did not stop with both CPUs halted"));
    }
    let word = |gpa: u64| m.read_obj::<u32>(gpa).map_err(|e| alloc::format!("guest memory at {:#x}: {}", gpa, e));
    let (bsp_id, bsp_cpuid) = (word(SMP_BSP_ID)?, word(SMP_BSP_CPUID)?);
    let (ap_id, ap_cpuid) = (word(SMP_AP_ID)?, word(SMP_AP_CPUID)?);
    if word(SMP_AP_DONE)? != SMP_AP_MARK {
        return Err(String::from("the second CPU never reached long mode"));
    }
    if (bsp_id, bsp_cpuid, ap_id, ap_cpuid) != (0, 0, 1, 1) {
        return Err(alloc::format!("the CPUs call themselves {} (CPUID {}) and {} (CPUID {}), not 0 and 1",
                                  bsp_id, bsp_cpuid, ap_id, ap_cpuid));
    }
    if word(SMP_IPI)? != 1 {
        return Err(String::from("the second CPU's IPI never reached the first"));
    }
    if word(SMP_TICK)? != 1 || word(SMP_BSP_DONE)? != SMP_BSP_MARK {
        return Err(String::from("the first CPU's APIC timer never interrupted it"));
    }
    let count = word(SMP_COUNT)?;
    if count != 0 {
        return Err(alloc::format!("the one-shot timer reads {} after it ran out, not 0", count));
    }
    if counts[1].started != 1 || counts[0].ipi_sent != SMP_BSP_IPIS || counts[1].ipi_sent != 1
        || counts[0].ipi_taken != 1 || counts[0].timer != 1
    {
        return Err(alloc::format!(
            "the counts are off: cpu 1 started {} times, sent {} IPIs; cpu 0 sent {}, took {}, its timer ran out {} times",
            counts[1].started, counts[1].ipi_sent, counts[0].ipi_sent, counts[0].ipi_taken, counts[0].timer));
    }
    Ok(String::from("cpu 1 started by INIT and a start-up IPI, came up in real mode and reached long mode, \
                     x2APIC ID 1 and CPUID's the same; its IPI reached cpu 0, whose one-shot APIC timer then ran out and interrupted it"))
}

/* ---- posted: interrupts from another CPU, taken in the guest ---- */

/* The posted guest: the smp guest's machine, asking for its interrupts to
 * be the CPU's to deliver (`LinuxGuest::set_apicv`). The first CPU starts
 * the second, as the smp guest's does, and spins with interrupts on and no
 * HLT, counting an IPI's handler, until it has counted `POSTED_IPIS`; the
 * second, in long mode, sends it that many fixed IPIs, one at a time --
 * each once the last is counted, since one of a vector already requested
 * would be taken with it. Under VT-x with posted interrupts each IPI is
 * posted in the first CPU's descriptor and its notification sent to the
 * CPU it runs on, which takes it in its guest: the first CPU leaves its
 * guest for its host's own interrupts alone, not once an IPI. Elsewhere the
 * host hands each over -- the first CPU kicked out of its guest for it.
 * The output of `nasm -f bin`: the first's at `ENTRY`, `bits 64`, the
 * second's at `SMP_AP_AT`, `bits 16` to `bits 64`. */
const POSTED_NAME: &str = "posted";
const POSTED_ABOUT: &str = "two CPUs running: the second sends the first a thousand IPIs while it spins -- under VT-x \
                            with posted interrupts each taken in its guest, without an exit";

const POSTED_BSP_CODE: &[u8] = &[
    0x48, 0x8D, 0x05, 0x76, 0x00, 0x00, 0x00,               // start: lea rax, [rel ipi] ; gate 0x40: the second CPU's IPI
    0xBF, 0x00, 0x64, 0x00, 0x00,                           // mov edi, 0x6400
    0xE8, 0x46, 0x00, 0x00, 0x00,                           // call gate
    0x0F, 0x01, 0x1D, 0x7F, 0x00, 0x00, 0x00,               // lidt [rel idtr]
    0xB9, 0x30, 0x08, 0x00, 0x00,                           // mov ecx, 0x830 ; ICR, to APIC ID 1
    0xBA, 0x01, 0x00, 0x00, 0x00,                           // mov edx, 1
    0xB8, 0x00, 0x45, 0x00, 0x00,                           // mov eax, 0x4500 ; INIT, asserted
    0x0F, 0x30,                                             // wrmsr
    0xB8, 0x00, 0x85, 0x00, 0x00,                           // mov eax, 0x8500 ; INIT, de-asserted
    0x0F, 0x30,                                             // wrmsr
    0xB8, 0x09, 0x06, 0x00, 0x00,                           // mov eax, 0x0609 ; start-up at 0x9000
    0x0F, 0x30,                                             // wrmsr
    0x0F, 0x30,                                             // wrmsr ; and again, as the MP protocol has it
    0xFB,                                                   // sti ; interrupts on, and no HLT: each IPI taken where it spins
    0x81, 0x3C, 0x25, 0x10, 0x70, 0x00, 0x00, 0xE8, 0x03, 0x00, 0x00, // .spin: cmp dword [0x7010], N
    0x72, 0xF3,                                             // jb .spin
    0xFA,                                                   // cli
    0xC7, 0x04, 0x25, 0x0C, 0x70, 0x00, 0x00, 0x50, 0x53, 0x54, 0x30, // mov dword [0x700C], 0x30545350 ; 'PST0'
    0xFA,                                                   // .dead: cli
    0xF4,                                                   // hlt
    0xEB, 0xFC,                                             // jmp .dead
    0x66, 0x89, 0x07,                                       // gate: mov word [rdi], ax
    0x66, 0xC7, 0x47, 0x02, 0x08, 0x00,                     // mov word [rdi + 2], 0x08
    0x66, 0xC7, 0x47, 0x04, 0x00, 0x8E,                     // mov word [rdi + 4], 0x8E00
    0x48, 0xC1, 0xE8, 0x10,                                 // shr rax, 16
    0x66, 0x89, 0x47, 0x06,                                 // mov word [rdi + 6], ax
    0x48, 0xC1, 0xE8, 0x10,                                 // shr rax, 16
    0x89, 0x47, 0x08,                                       // mov dword [rdi + 8], eax
    0xC7, 0x47, 0x0C, 0x00, 0x00, 0x00, 0x00,               // mov dword [rdi + 12], 0
    0xC3,                                                   // ret
    0xFF, 0x04, 0x25, 0x10, 0x70, 0x00, 0x00,               // ipi: inc dword [0x7010]
    0x50,                                                   // push rax
    0x51,                                                   // push rcx
    0x52,                                                   // push rdx
    0xB9, 0x0B, 0x08, 0x00, 0x00,                           // mov ecx, 0x80B
    0x31, 0xC0,                                             // xor eax, eax
    0x31, 0xD2,                                             // xor edx, edx
    0x0F, 0x30,                                             // wrmsr
    0x5A,                                                   // pop rdx
    0x59,                                                   // pop rcx
    0x58,                                                   // pop rax
    0x48, 0xCF,                                             // iretq
    0x0F, 0x04,                                             // idtr: dw 0x41 * 16 - 1 ; 0x41 gates
    0x00, 0x60, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,         // dq 0x6000
];

const POSTED_AP_CODE: &[u8] = &[
    0xFA,                                                   // cli
    0x31, 0xC0,                                             // xor ax, ax
    0x8E, 0xD8,                                             // mov ds, ax
    0x66, 0x0F, 0x01, 0x16, 0x8F, 0x90,                     // o32 lgdt [gdtr]
    0x0F, 0x20, 0xC0,                                       // mov eax, cr0
    0x0C, 0x01,                                             // or al, 1 ; PE
    0x0F, 0x22, 0xC0,                                       // mov cr0, eax
    0x66, 0xEA, 0x1B, 0x90, 0x00, 0x00, 0x28, 0x00,         // jmp dword 0x28:ap32
    0x66, 0xB8, 0x10, 0x00,                                 // ap32: mov ax, 0x10
    0x8E, 0xD8,                                             // mov ds, ax
    0x8E, 0xC0,                                             // mov es, ax
    0x8E, 0xD0,                                             // mov ss, ax
    0x0F, 0x20, 0xE0,                                       // mov eax, cr4
    0x83, 0xC8, 0x20,                                       // or eax, 0x20 ; PAE
    0x0F, 0x22, 0xE0,                                       // mov cr4, eax
    0xB8, 0x00, 0x20, 0x00, 0x00,                           // mov eax, 0x2000 ; the first CPU's PML4
    0x0F, 0x22, 0xD8,                                       // mov cr3, eax
    0xB9, 0x80, 0x00, 0x00, 0xC0,                           // mov ecx, 0xc0000080 ; EFER.LME
    0x0F, 0x32,                                             // rdmsr
    0x0D, 0x00, 0x01, 0x00, 0x00,                           // or eax, 0x100
    0x0F, 0x30,                                             // wrmsr
    0x0F, 0x20, 0xC0,                                       // mov eax, cr0
    0x0D, 0x00, 0x00, 0x00, 0x80,                           // or eax, 0x80000000 ; PG: long mode
    0x0F, 0x22, 0xC0,                                       // mov cr0, eax
    0xEA, 0x56, 0x90, 0x00, 0x00, 0x08, 0x00,               // jmp 0x08:ap64
    0xBC, 0x00, 0xE0, 0x00, 0x00,                           // ap64: mov rsp, 0xe000
    0xB9, 0x30, 0x08, 0x00, 0x00,                           // mov ecx, 0x830 ; ICR: vector 0x40, fixed, to APIC ID 0
    0x31, 0xD2,                                             // xor edx, edx
    0x31, 0xDB,                                             // xor ebx, ebx ; IPIs sent
    0xB8, 0x40, 0x00, 0x00, 0x00,                           // .send: mov eax, 0x40
    0x0F, 0x30,                                             // wrmsr
    0xFF, 0xC3,                                             // inc ebx
    0xF3, 0x90,                                             // .wait: pause ; until the first CPU has taken it: an IPI of the same vector pending would take the next with it
    0x39, 0x1C, 0x25, 0x10, 0x70, 0x00, 0x00,               // cmp dword [0x7010], ebx
    0x72, 0xF5,                                             // jb .wait
    0x81, 0xFB, 0xE8, 0x03, 0x00, 0x00,                     // cmp ebx, N
    0x72, 0xE4,                                             // jb .send
    0xC7, 0x04, 0x25, 0x08, 0x71, 0x00, 0x00, 0x41, 0x50, 0x36, 0x34, // mov dword [0x7108], 0x34365041 ; 'AP64'
    0xFA,                                                   // .dead: cli
    0xF4,                                                   // hlt
    0xEB, 0xFC,                                             // jmp .dead
    0x2F, 0x00,                                             // gdtr: dw 6 * 8 - 1
    0x00, 0x10, 0x00, 0x00,                                 // dd 0x1000
];

/* What the guest leaves at `RESULTS`: the second CPU's IPIs the first
 * counted at +0x10, 'PST0' at +0xC once it had all, and the second's 'AP64'
 * at +0x108 once it had sent them. */
const POSTED_COUNT: u64 = RESULTS + 0x10;
const POSTED_BSP_DONE: u64 = RESULTS + 0xC;
const POSTED_AP_DONE: u64 = RESULTS + 0x108;
const POSTED_BSP_MARK: u32 = u32::from_le_bytes(*b"PST0");
/// The IPIs the second CPU sends.
const POSTED_IPIS: u64 = 1000;
/// Under posted interrupts: the most the first CPU may have left its guest
/// while they came -- its host's own interrupts, a tenth of them at most --
/// and the fewest of them a notification has to have been sent for.
const POSTED_MOST_EXITS: u64 = POSTED_IPIS / 10;
const POSTED_FEWEST_NOTIFIED: u64 = POSTED_IPIS * 9 / 10;

const POSTED_GUEST: SmpGuest = SmpGuest {
    name: POSTED_NAME,
    about: POSTED_ABOUT,
    bsp: POSTED_BSP_CODE,
    ap: POSTED_AP_CODE,
    apicv: true,
    check: check_posted,
};

fn check_posted(m: &GuestMemory, stopped: &Stopped, counts: &[Counts; 2], posted: (u64, u64), by_cpu: bool)
    -> core::result::Result<String, String>
{
    if !matches!(stopped.stop, GuestStop::Halted { .. }) {
        return Err(String::from("it did not stop with both CPUs halted"));
    }
    let word = |gpa: u64| m.read_obj::<u32>(gpa).map_err(|e| alloc::format!("guest memory at {:#x}: {}", gpa, e));
    if word(POSTED_AP_DONE)? != SMP_AP_MARK || word(POSTED_BSP_DONE)? != POSTED_BSP_MARK {
        return Err(String::from("it never reached its end"));
    }
    let count = u64::from(word(POSTED_COUNT)?);
    if count != POSTED_IPIS || counts[1].ipi_sent != POSTED_IPIS {
        return Err(alloc::format!("the first CPU counted {} IPIs of the {} the second sent, not {}",
                                  count, counts[1].ipi_sent, POSTED_IPIS));
    }
    let (n_posted, notified) = posted;
    if !by_cpu {
        if n_posted != 0 {
            return Err(alloc::format!("{} interrupts posted where nothing takes them so", n_posted));
        }
        return Ok(alloc::format!("the first CPU took all {} of the second's IPIs while it spun, the host handing each \
                                  over: it left its guest {} times", POSTED_IPIS, counts[0].exits));
    }
    if n_posted != POSTED_IPIS || notified < POSTED_FEWEST_NOTIFIED || counts[0].exits > POSTED_MOST_EXITS {
        return Err(alloc::format!("{} IPIs posted, {} notified, the first CPU leaving its guest {} times -- not {}, \
                                   {} or more, and {} at most", n_posted, notified, counts[0].exits, POSTED_IPIS,
                                  POSTED_FEWEST_NOTIFIED, POSTED_MOST_EXITS));
    }
    Ok(alloc::format!("the first CPU took all {} of the second's IPIs while it spun, each posted and {} notified -- \
                       taken in its guest, which it left {} times", POSTED_IPIS, notified, counts[0].exits))
}

/* The ioapic guest: the smp guest's machine with an IO-APIC, its first CPU
 * alone running -- the second waits for a start-up IPI it is never sent --
 * and its local APIC in xAPIC mode, as a machine with an IO-APIC has it
 * (`LinuxGuest::new`). It reads the IO-APIC's version, then wires the
 * serial port's pin, 4, to itself through its page, as an edge: enabling
 * the THR-empty interrupt raises the line, an edge; writing a byte pulses
 * it, another; masked, a byte's pulse is lost, and unmasking an
 * edge-triggered pin sends nothing. Then as a level: the line up, sent,
 * and sent again at each EOI while it stays up -- the entry's remote IRR
 * read set in the handler -- until the third handler reads IIR, which
 * takes the THR-empty interrupt back and the line down; its EOI then sends
 * nothing, and the entry after reads its remote IRR clear. Every EOI is a
 * write of the xAPIC page. The output of clang (Intel syntax), `bits 64`
 * at `ENTRY`, shown in NASM's words. */
const IOAPIC_NAME: &str = "ioapic";
const IOAPIC_ABOUT: &str = "an IO-APIC, through its page: the serial port's pin as an edge, then as a level \
                            ended by EOI and sent again while its line stays up";

const IOAPIC_CODE: &[u8] = &[
    0x48, 0x8D, 0x05, 0xF6, 0x00, 0x00, 0x00,               // lea rax, [rel edge] ; gate 0x50: the edge-triggered pin's handler
    0xBF, 0x00, 0xA5, 0x00, 0x00,                           // mov edi, 0xA500
    0xE8, 0xC6, 0x00, 0x00, 0x00,                           // call gate
    0x48, 0x8D, 0x05, 0xFB, 0x00, 0x00, 0x00,               // lea rax, [rel level] ; gate 0x51: the level-triggered pin's
    0xBF, 0x10, 0xA5, 0x00, 0x00,                           // mov edi, 0xA510
    0xE8, 0xB5, 0x00, 0x00, 0x00,                           // call gate
    0x0F, 0x01, 0x1D, 0x26, 0x01, 0x00, 0x00,               // lidt [rel idtr]
    0xBE, 0x00, 0x00, 0xC0, 0xFE,                           // mov esi, 0xFEC00000 ; the IO-APIC
    0xC7, 0x06, 0x01, 0x00, 0x00, 0x00,                     // mov dword [rsi], 1 ; IOREGSEL: the version register
    0x8B, 0x46, 0x10,                                       // mov eax, dword [rsi + 0x10] ; IOWIN
    0x89, 0x04, 0x25, 0x00, 0x70, 0x00, 0x00,               // mov dword [0x7000], eax
    0xC7, 0x06, 0x19, 0x00, 0x00, 0x00,                     // mov dword [rsi], 0x19 ; pin 4's entry, high half: to APIC ID 0
    0xC7, 0x46, 0x10, 0x00, 0x00, 0x00, 0x00,               // mov dword [rsi + 0x10], 0
    0xC7, 0x06, 0x18, 0x00, 0x00, 0x00,                     // mov dword [rsi], 0x18 ; low half: vector 0x50, fixed, physical, edge
    0xC7, 0x46, 0x10, 0x50, 0x00, 0x00, 0x00,               // mov dword [rsi + 0x10], 0x50
    0x66, 0xBA, 0xF9, 0x03,                                 // mov dx, 0x3F9 ; IER: the THR-empty interrupt on, the line up -- an edge
    0xB0, 0x02,                                             // mov al, 2
    0xEE,                                                   // out dx, al
    0xFB,                                                   // .w1: sti ; its interrupt taken in the halt the sti's shadow covers
    0xF4,                                                   // hlt
    0xFA,                                                   // cli
    0x83, 0x3C, 0x25, 0x04, 0x70, 0x00, 0x00, 0x01,         // cmp dword [0x7004], 1
    0x72, 0xF3,                                             // jb .w1
    0x66, 0xBA, 0xF8, 0x03,                                 // mov dx, 0x3F8 ; a byte written: the line pulsed -- an edge
    0xB0, 0x78,                                             // mov al, 0x78
    0xEE,                                                   // out dx, al
    0xFB,                                                   // .w2: sti
    0xF4,                                                   // hlt
    0xFA,                                                   // cli
    0x83, 0x3C, 0x25, 0x04, 0x70, 0x00, 0x00, 0x02,         // cmp dword [0x7004], 2
    0x72, 0xF3,                                             // jb .w2
    0xC7, 0x46, 0x10, 0x50, 0x00, 0x01, 0x00,               // mov dword [rsi + 0x10], 0x10050 ; masked: a byte's pulse is lost
    0xEE,                                                   // out dx, al
    0xC7, 0x46, 0x10, 0x50, 0x00, 0x00, 0x00,               // mov dword [rsi + 0x10], 0x50 ; and unmasking an edge-triggered pin sends nothing
    0xFB,                                                   // sti
    0xB9, 0x10, 0x00, 0x00, 0x00,                           // mov ecx, 16
    0xE6, 0x80,                                             // .s1: out 0x80, al ; exits, at each of which one pending would go in
    0xE2, 0xFC,                                             // loop .s1
    0xFA,                                                   // cli
    0x66, 0xBA, 0xF9, 0x03,                                 // mov dx, 0x3F9 ; IER 0: the line down
    0x31, 0xC0,                                             // xor eax, eax
    0xEE,                                                   // out dx, al
    0xC7, 0x46, 0x10, 0x51, 0x80, 0x00, 0x00,               // mov dword [rsi + 0x10], 0x8051 ; vector 0x51, level-triggered
    0xB0, 0x02,                                             // mov al, 2 ; the line up: sent, and again at each EOI while it stays up
    0xEE,                                                   // out dx, al
    0xFB,                                                   // .w3: sti
    0xF4,                                                   // hlt
    0xFA,                                                   // cli
    0x83, 0x3C, 0x25, 0x08, 0x70, 0x00, 0x00, 0x03,         // cmp dword [0x7008], 3
    0x72, 0xF3,                                             // jb .w3
    0xC7, 0x06, 0x18, 0x00, 0x00, 0x00,                     // mov dword [rsi], 0x18
    0x8B, 0x46, 0x10,                                       // mov eax, dword [rsi + 0x10] ; the entry after: remote IRR clear
    0x89, 0x04, 0x25, 0x10, 0x70, 0x00, 0x00,               // mov dword [0x7010], eax
    0xC7, 0x04, 0x25, 0x14, 0x70, 0x00, 0x00, 0x49, 0x4F, 0x41, 0x50, // mov dword [0x7014], 0x50414F49 ; 'IOAP'
    0xFA,                                                   // .dead: cli
    0xF4,                                                   // hlt
    0xEB, 0xFC,                                             // jmp .dead
    0x66, 0x89, 0x07,                                       // gate: mov word [rdi], ax ; an interrupt gate for the handler at rax
    0x66, 0xC7, 0x47, 0x02, 0x08, 0x00,                     // mov word [rdi + 2], 0x08
    0x66, 0xC7, 0x47, 0x04, 0x00, 0x8E,                     // mov word [rdi + 4], 0x8E00
    0x48, 0xC1, 0xE8, 0x10,                                 // shr rax, 16
    0x66, 0x89, 0x47, 0x06,                                 // mov word [rdi + 6], ax
    0x48, 0xC1, 0xE8, 0x10,                                 // shr rax, 16
    0x89, 0x47, 0x08,                                       // mov dword [rdi + 8], eax
    0xC7, 0x47, 0x0C, 0x00, 0x00, 0x00, 0x00,               // mov dword [rdi + 12], 0
    0xC3,                                                   // ret
    0x50,                                                   // edge: push rax
    0xFF, 0x04, 0x25, 0x04, 0x70, 0x00, 0x00,               // inc dword [0x7004]
    0xB8, 0xB0, 0x00, 0xE0, 0xFE,                           // mov eax, 0xFEE000B0 ; EOI
    0xC7, 0x00, 0x00, 0x00, 0x00, 0x00,                     // mov dword [rax], 0
    0x58,                                                   // pop rax
    0x48, 0xCF,                                             // iretq
    0x50,                                                   // level: push rax
    0x52,                                                   // push rdx
    0xFF, 0x04, 0x25, 0x08, 0x70, 0x00, 0x00,               // inc dword [0x7008]
    0xB8, 0x00, 0x00, 0xC0, 0xFE,                           // mov eax, 0xFEC00000
    0xC7, 0x00, 0x18, 0x00, 0x00, 0x00,                     // mov dword [rax], 0x18
    0x8B, 0x50, 0x10,                                       // mov edx, dword [rax + 0x10] ; the entry in service: remote IRR set
    0x89, 0x14, 0x25, 0x0C, 0x70, 0x00, 0x00,               // mov dword [0x700C], edx
    0x83, 0x3C, 0x25, 0x08, 0x70, 0x00, 0x00, 0x03,         // cmp dword [0x7008], 3
    0x72, 0x05,                                             // jb .eoi
    0x66, 0xBA, 0xFA, 0x03,                                 // mov dx, 0x3FA ; the third: IIR read, the THR-empty interrupt taken back
    0xEC,                                                   // in al, dx
    0xB8, 0xB0, 0x00, 0xE0, 0xFE,                           // .eoi: mov eax, 0xFEE000B0 ; EOI: back to the IO-APIC
    0xC7, 0x00, 0x00, 0x00, 0x00, 0x00,                     // mov dword [rax], 0
    0x5A,                                                   // pop rdx
    0x58,                                                   // pop rax
    0x48, 0xCF,                                             // iretq
    0x1F, 0x05,                                             // idtr: dw 0x51F ; 0x52 gates
    0x00, 0xA0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,         // dq 0xA000
];

/* What the guest leaves at `RESULTS`: the IO-APIC's version at +0, the edge
 * interrupts taken at +4 and the level ones at +8, pin 4's entry as the
 * last level handler read it at +0xC and after at +0x10, and 'IOAP' at
 * +0x14 once done. Its IDT is at 0xA000 (0x52 gates), and the IO-APIC's
 * and the local APIC's pages are mapped to themselves, 2 MiB each, through
 * `PD_MMIO`. */
const IOAPIC_VERSION: u64 = RESULTS;
const IOAPIC_EDGES: u64 = RESULTS + 0x4;
const IOAPIC_LEVELS: u64 = RESULTS + 0x8;
const IOAPIC_IN_SERVICE: u64 = RESULTS + 0xC;
const IOAPIC_AFTER: u64 = RESULTS + 0x10;
const IOAPIC_DONE: u64 = RESULTS + 0x14;
const IOAPIC_MARK: u32 = u32::from_le_bytes(*b"IOAP");
/// What the version register reads: version 0x20, 24 entries.
const IOAPIC_VERSION_READ: u32 = 0x0017_0020;
/// Pin 4's entry, level-triggered with vector 0x51, and its remote IRR.
const IOAPIC_LEVEL_ENTRY: u32 = 0x8051;
const IOAPIC_REMOTE_IRR: u32 = 1 << 14;
/// The interrupts the guest is to take: two edges, three levels.
const IOAPIC_EDGES_WANTED: u32 = 2;
const IOAPIC_LEVELS_WANTED: u32 = 3;

/// The guests' machine for a guest with an IO-APIC: `smp_board`'s, but the
/// GDT without the 32-bit segment, its `code`, and the IO-APIC's and the
/// local APIC's pages mapped for it.
fn ioapic_board(m: &GuestMemory, bsp: &mut GuestCpu, code: &[u8]) -> Result<()> {
    let tss_low = TSS_LIMIT | (TSS & 0xFF_FFFF) << 16 | TSS_BUSY_PRESENT << 40 | (TSS >> 24 & 0xFF) << 56;
    let tss_high = TSS >> 32;
    for (i, entry) in [0, GDT_CODE64, GDT_DATA, tss_low, tss_high].iter().enumerate() {
        m.write_obj(GDT + i as u64 * 8, entry)?;
    }
    m.write_obj(PML4, &(PDPT | PTE_P_W))?;
    m.write_obj(PDPT, &(PD_LOW | PTE_P_W))?;
    m.write_obj(PD_LOW, &(PTE_P_W | PTE_LARGE))?;
    m.write_obj(PDPT + MMIO_GIB * 8, &(PD_MMIO | PTE_P_W))?;
    for page in [crate::devices::ioapic::BASE, crate::lapic::DEFAULT_BASE] {
        let index = (page - MMIO_GIB * GIB) >> 21;
        m.write_obj(PD_MMIO + index * 8, &((page & !0x1F_FFFF) | PTE_P_W | PTE_LARGE))?;
    }
    m.write(ENTRY, code)?;
    bsp.backend_mut().long_mode(&LongMode {
        entry: ENTRY,
        stack: STACK,
        cr3: PML4,
        gdt: GDT,
        gdt_limit: (GDT_ENTRIES * 8 - 1) as u16,
        idt_limit: NO_IDT,
        code_selector: 0x08,
        data_selector: 0x10,
        tss_selector: 0x18,
        tss: TSS,
    });
    Ok(())
}

/// A guest of the IO-APIC's machine (`ioapic_board`): its name, what it
/// does, its code, whether its interrupts are the CPU's to deliver where it
/// can (`LinuxGuest::set_apicv`), and what it has to have done -- by its
/// memory, how it stopped, what the IO-APIC did, what its first CPU
/// counted, and whether that CPU had a virtual APIC.
struct IoGuest {
    name: &'static str,
    about: &'static str,
    code: &'static [u8],
    apicv: bool,
    check: fn(&GuestMemory, &Stopped, &crate::devices::ioapic::Stats, &Counts, bool)
        -> core::result::Result<String, String>,
}

const IOAPIC_GUEST: IoGuest =
    IoGuest { name: IOAPIC_NAME, about: IOAPIC_ABOUT, code: IOAPIC_CODE, apicv: false, check: check_ioapic };

/// Run a guest of the IO-APIC's machine: its first CPU on this task, its
/// second -- which only waits -- on a task of its own, so that it is found
/// asleep when the first stops.
#[inline(never)]
fn run_ioapic(machine: &Arc<Machine>, spec: &IoGuest, out: &mut dyn Write) -> bool {
    let _ = writeln!(out, "hv: guest {} -- {}", spec.name, spec.about);
    let fail = |out: &mut dyn Write, why: &str| {
        let _ = writeln!(out, "hv: guest {} FAILED -- {}", spec.name, why);
        false
    };
    let Some(doorbells) = Doorbells::new(2) else { return fail(out, "out of memory") };
    let (mut guest, mut cpus) = match LinuxGuest::new(machine, MEMORY, false, 2, Arc::new(doorbells), true, true) {
        Ok(made) => made,
        Err(e) => return fail(out, &alloc::format!("could not be made: {}", e)),
    };
    let Some(ap) = second_cpu(&mut cpus) else { return fail(out, "no second CPU") };
    let Some(bsp) = cpus.first_mut() else { return fail(out, "no first CPU") };
    if let Err(e) = ioapic_board(guest.memory(), &mut *bsp, spec.code) {
        return fail(out, &alloc::format!("could not be made: {}", e));
    }
    guest.set_apicv(spec.apicv);
    let vapic = spec.apicv && bsp.backend_mut().has_vapic();
    let guest = Arc::new(guest);
    let Some(ap_counts) = kcore::sync::Mutex::new(Counts::default()) else { return fail(out, "out of memory") };
    let ap_counts = Arc::new(ap_counts);

    let here = kcore::cpu::id();
    let enabled = machine.enabled_mask();
    let ap_cpu = enabled.iter().find(|&c| c != here).unwrap_or(here);
    let start = time::boot_time_ns();
    let deadline = start.saturating_add(SMP_BUDGET_MS * kcore::consts::NS_PER_MS);
    let run = SmpAp { guest: guest.clone(), cpus: ap, machine: machine.clone(), deadline, counts: ap_counts.clone() };
    let Some(task) = kcore::task::spawn_on_with("hv/io/cpu1", CpuSet::one(ap_cpu as usize), run, smp_ap) else {
        return fail(out, "no task for its second CPU");
    };
    let counts = guest.run(&mut *bsp, machine, deadline, &Quiet);
    drop(task);
    drop(cpus);
    let ns = time::boot_time_ns().saturating_sub(start);
    let stopped = guest.take_stopped()
        .unwrap_or(Stopped { stop: GuestStop::Requested, cpu: 0, dump: String::new() });
    if let GuestStop::Refused(Refusal::NotOn(cpu)) = stopped.stop {
        let _ = writeln!(out, "hv: guest {} not run -- the extension is not on for cpu {}: hv on first", spec.name, cpu);
        return false;
    }
    let host = guest.cpu_states().first().and_then(|&(_, h)| h);
    match host {
        Some(h) => { let _ = writeln!(out, "  ran on     cpu {}, {} us", h, ns / kcore::consts::NS_PER_US); }
        None => { let _ = writeln!(out, "  ran on     no cpu, {} us", ns / kcore::consts::NS_PER_US); }
    }
    let stats = guest.ioapic_stats().unwrap_or_default();
    let _ = writeln!(out, "  exits      {} ({} port in, {} port out, {} MMIO accesses performed, {} hlt); the IO-APIC sent {}, {} of them levels, {} ended by EOI",
                     counts.exits, counts.port_in, counts.port_out, counts.mmio_done, counts.hlt,
                     stats.sent, stats.level, stats.eois);
    let mut says = String::new();
    let _ = match stopped.stop {
        GuestStop::Halted { rip } => write!(says, "cpu 0 halted with interrupts off at {:#x}, cpu 1 never started", rip),
        ref other => describe_stop(other, 2, SMP_BUDGET_MS, &mut says),
    };
    let _ = writeln!(out, "  stopped    {}", says);

    match (spec.check)(guest.memory(), &stopped, &stats, &counts, vapic) {
        Ok(checked) => {
            let _ = writeln!(out, "  checked    {}", checked);
            let _ = writeln!(out, "hv: guest {} ok", spec.name);
            true
        }
        Err(why) => {
            let _ = writeln!(out, "hv: guest {} FAILED -- {}", spec.name, why);
            let _ = writeln!(out, "  cpu {} as it stopped:", stopped.cpu);
            let _ = out.write_str(&stopped.dump);
            false
        }
    }
}

fn check_ioapic(m: &GuestMemory, stopped: &Stopped, stats: &crate::devices::ioapic::Stats, _counts: &Counts,
                _vapic: bool) -> core::result::Result<String, String>
{
    if !matches!(stopped.stop, GuestStop::Halted { .. }) {
        return Err(String::from("it did not run to its halt"));
    }
    let word = |gpa: u64| m.read_obj::<u32>(gpa).map_err(|e| alloc::format!("guest memory at {:#x}: {}", gpa, e));
    if word(IOAPIC_DONE)? != IOAPIC_MARK {
        return Err(String::from("it never reached its end"));
    }
    let version = word(IOAPIC_VERSION)?;
    if version != IOAPIC_VERSION_READ {
        return Err(alloc::format!("the version register reads {:#x}, not {:#x}", version, IOAPIC_VERSION_READ));
    }
    let (edges, levels) = (word(IOAPIC_EDGES)?, word(IOAPIC_LEVELS)?);
    if edges != IOAPIC_EDGES_WANTED || levels != IOAPIC_LEVELS_WANTED {
        return Err(alloc::format!("it took {} edge interrupts and {} level ones, not {} and {}",
                                  edges, levels, IOAPIC_EDGES_WANTED, IOAPIC_LEVELS_WANTED));
    }
    let (in_service, after) = (word(IOAPIC_IN_SERVICE)?, word(IOAPIC_AFTER)?);
    if in_service != IOAPIC_LEVEL_ENTRY | IOAPIC_REMOTE_IRR || after != IOAPIC_LEVEL_ENTRY {
        return Err(alloc::format!("pin 4's entry read {:#x} in service and {:#x} after, not {:#x} and {:#x}",
                                  in_service, after, IOAPIC_LEVEL_ENTRY | IOAPIC_REMOTE_IRR, IOAPIC_LEVEL_ENTRY));
    }
    let wanted = u64::from(IOAPIC_EDGES_WANTED + IOAPIC_LEVELS_WANTED);
    let levels = u64::from(IOAPIC_LEVELS_WANTED);
    if stats.sent != wanted || stats.level != levels || stats.eois != levels || stats.dropped != 0 || stats.untaken != 0 {
        return Err(alloc::format!("the IO-APIC sent {} ({} levels), ended {}, dropped {} and saw {} levels no APIC \
                                   took, not {} ({}), {}, 0 and 0", stats.sent, stats.level, stats.eois, stats.dropped,
                                  stats.untaken, wanted, levels, levels));
    }
    Ok(String::from("version 0x20's 24 pins; two edges taken, none while masked; three levels, each sent again \
                     at its EOI while the line stayed up, its remote IRR set in service and clear after"))
}

/* ---- apicv: a local APIC's interrupts, the CPU's to deliver and end ---- */

/* The apicv guest: the ioapic guest's machine, its first CPU's local APIC
 * taken to x2APIC mode -- by the base MSR, from the xAPIC mode a machine
 * with an IO-APIC leaves it in -- where under VT-x the CPU delivers its
 * interrupts itself and performs its EOIs, task-priority writes and
 * self-IPIs (virtual-interrupt delivery, `crate::vmx::Vcpu::load_apic`),
 * and elsewhere the run loop injects them: what the guest sees has to be the
 * same. With CR8 at 5 it sends itself 0x50 and 0x30, neither above the
 * class, takes neither -- at instruction boundaries with interrupts on, and
 * over an exit -- and reads both in IRR. CR8 0: 0x50 comes first, its
 * handler reading it in ISR; then 0x30, whose handler sends itself 0x70 and
 * takes it nested, ISR read with both in service, before its own EOI. Then
 * the serial port's pin through the IO-APIC as a level, three times, each
 * ended by the x2APIC's EOI -- which under virtual-interrupt delivery the CPU
 * performs, and stops the guest after, the vector being level-triggered:
 * for the IO-APIC to hear of it and send again while the line stays up. Last,
 * ISR read whole: nothing left in service. The output of `nasm -f bin`,
 * `bits 64` and `org 0x8000`, its source's comments and labels. */
const APICV_NAME: &str = "apicv";
const APICV_ABOUT: &str = "an x2APIC's interrupts -- self-IPIs held by CR8 and taken by priority, one nested, and a \
                           level from the IO-APIC ended by EOI -- the CPU's to deliver and end under VT-x";

const APICV_CODE: &[u8] = &[
    0x48, 0x8D, 0x05, 0x9E, 0x01, 0x00, 0x00,               // start: lea rax, [rel h30] ; gate 0x30: a self-IPI below the task priority
    0xBF, 0x00, 0xA3, 0x00, 0x00,                           // mov edi, 0xA300
    0xE8, 0x23, 0x01, 0x00, 0x00,                           // call gate
    0x48, 0x8D, 0x05, 0xEA, 0x01, 0x00, 0x00,               // lea rax, [rel h41] ; gate 0x41: the serial port's pin, level-triggered
    0xBF, 0x10, 0xA4, 0x00, 0x00,                           // mov edi, 0xA410
    0xE8, 0x12, 0x01, 0x00, 0x00,                           // call gate
    0x48, 0x8D, 0x05, 0x5A, 0x01, 0x00, 0x00,               // lea rax, [rel h50] ; gate 0x50: a self-IPI at the task priority's class
    0xBF, 0x00, 0xA5, 0x00, 0x00,                           // mov edi, 0xA500
    0xE8, 0x01, 0x01, 0x00, 0x00,                           // call gate
    0x48, 0x8D, 0x05, 0x98, 0x01, 0x00, 0x00,               // lea rax, [rel h70] ; gate 0x70: a self-IPI over one in service
    0xBF, 0x00, 0xA7, 0x00, 0x00,                           // mov edi, 0xA700
    0xE8, 0xF0, 0x00, 0x00, 0x00,                           // call gate
    0x0F, 0x01, 0x1D, 0xED, 0x01, 0x00, 0x00,               // lidt [rel idtr]
    0xB9, 0x1B, 0x00, 0x00, 0x00,                           // mov ecx, 0x1B ; IA32_APIC_BASE: firmware left xAPIC mode, the machine having an IO-APIC
    0x0F, 0x32,                                             // rdmsr
    0x0D, 0x00, 0x04, 0x00, 0x00,                           // or eax, 0x400 ; EXTD: x2APIC mode, its registers MSRs from here
    0x0F, 0x30,                                             // wrmsr
    0xB9, 0x0F, 0x08, 0x00, 0x00,                           // mov ecx, 0x80F ; SVR: on
    0x31, 0xD2,                                             // xor edx, edx
    0xB8, 0xFF, 0x01, 0x00, 0x00,                           // mov eax, 0x1FF
    0x0F, 0x30,                                             // wrmsr
    0xB8, 0x05, 0x00, 0x00, 0x00,                           // mov eax, 5 ; CR8 5: the task priority's class
    0x44, 0x0F, 0x22, 0xC0,                                 // mov cr8, rax
    0xB9, 0x3F, 0x08, 0x00, 0x00,                           // mov ecx, 0x83F ; SELF_IPI: 0x50 and 0x30, neither above class 5 -- held
    0xB8, 0x50, 0x00, 0x00, 0x00,                           // mov eax, 0x50
    0x0F, 0x30,                                             // wrmsr
    0xB8, 0x30, 0x00, 0x00, 0x00,                           // mov eax, 0x30
    0x0F, 0x30,                                             // wrmsr
    0xFB,                                                   // sti
    0x90,                                                   // nop ; boundaries with interrupts on, and an exit: none may come
    0xE6, 0x80,                                             // out 0x80, al
    0x90,                                                   // nop
    0xFA,                                                   // cli
    0x8B, 0x04, 0x25, 0x08, 0x70, 0x00, 0x00,               // mov eax, dword [0x7008]
    0x89, 0x04, 0x25, 0x20, 0x70, 0x00, 0x00,               // mov dword [0x7020], eax ; what came while held: none
    0xB9, 0x21, 0x08, 0x00, 0x00,                           // mov ecx, 0x821 ; IRR, vectors 0x20-0x3F: 0x30 requested
    0x0F, 0x32,                                             // rdmsr
    0x89, 0x04, 0x25, 0x0C, 0x70, 0x00, 0x00,               // mov dword [0x700C], eax
    0xB9, 0x22, 0x08, 0x00, 0x00,                           // mov ecx, 0x822 ; IRR, vectors 0x40-0x5F: 0x50 requested
    0x0F, 0x32,                                             // rdmsr
    0x89, 0x04, 0x25, 0x10, 0x70, 0x00, 0x00,               // mov dword [0x7010], eax
    0x31, 0xC0,                                             // xor eax, eax ; CR8 0: 0x50 first, then 0x30 -- inside whose handler 0x70
    0x44, 0x0F, 0x22, 0xC0,                                 // mov cr8, rax
    0xFB,                                                   // .w1: sti
    0xF4,                                                   // hlt
    0xFA,                                                   // cli
    0x83, 0x3C, 0x25, 0x08, 0x70, 0x00, 0x00, 0x04,         // cmp dword [0x7008], 4
    0x72, 0xF3,                                             // jb .w1
    0xBE, 0x00, 0x00, 0xC0, 0xFE,                           // mov esi, 0xFEC00000 ; the IO-APIC: pin 4 to APIC ID 0, vector 0x41, level-triggered
    0xC7, 0x06, 0x19, 0x00, 0x00, 0x00,                     // mov dword [rsi], 0x19
    0xC7, 0x46, 0x10, 0x00, 0x00, 0x00, 0x00,               // mov dword [rsi + 0x10], 0
    0xC7, 0x06, 0x18, 0x00, 0x00, 0x00,                     // mov dword [rsi], 0x18
    0xC7, 0x46, 0x10, 0x41, 0x80, 0x00, 0x00,               // mov dword [rsi + 0x10], 0x8041
    0x66, 0xBA, 0xF9, 0x03,                                 // mov dx, 0x3F9 ; IER: THR empty -- the line up, sent, and again at each EOI while it stays up
    0xB0, 0x02,                                             // mov al, 2
    0xEE,                                                   // out dx, al
    0xFB,                                                   // .w2: sti
    0xF4,                                                   // hlt
    0xFA,                                                   // cli
    0x83, 0x3C, 0x25, 0x24, 0x70, 0x00, 0x00, 0x03,         // cmp dword [0x7024], 3
    0x72, 0xF3,                                             // jb .w2
    0xC7, 0x06, 0x18, 0x00, 0x00, 0x00,                     // mov dword [rsi], 0x18
    0x8B, 0x46, 0x10,                                       // mov eax, dword [rsi + 0x10] ; pin 4's entry after: remote IRR clear
    0x89, 0x04, 0x25, 0x2C, 0x70, 0x00, 0x00,               // mov dword [0x702C], eax
    0x31, 0xDB,                                             // xor ebx, ebx ; ISR, all eight words: nothing left in service
    0xB9, 0x10, 0x08, 0x00, 0x00,                           // mov ecx, 0x810
    0x0F, 0x32,                                             // .isr: rdmsr
    0x09, 0xC3,                                             // or ebx, eax
    0xFF, 0xC1,                                             // inc ecx
    0x81, 0xF9, 0x18, 0x08, 0x00, 0x00,                     // cmp ecx, 0x818
    0x72, 0xF2,                                             // jb .isr
    0x89, 0x1C, 0x25, 0x30, 0x70, 0x00, 0x00,               // mov dword [0x7030], ebx
    0xC7, 0x04, 0x25, 0x34, 0x70, 0x00, 0x00, 0x41, 0x50, 0x49, 0x43, // mov dword [0x7034], 0x43495041 ; 'APIC'
    0xFA,                                                   // .dead: cli
    0xF4,                                                   // hlt
    0xEB, 0xFC,                                             // jmp .dead
    0x66, 0x89, 0x07,                                       // gate: mov word [rdi], ax
    0x66, 0xC7, 0x47, 0x02, 0x08, 0x00,                     // mov word [rdi + 2], 0x08
    0x66, 0xC7, 0x47, 0x04, 0x00, 0x8E,                     // mov word [rdi + 4], 0x8E00
    0x48, 0xC1, 0xE8, 0x10,                                 // shr rax, 16
    0x66, 0x89, 0x47, 0x06,                                 // mov word [rdi + 6], ax
    0x48, 0xC1, 0xE8, 0x10,                                 // shr rax, 16
    0x89, 0x47, 0x08,                                       // mov dword [rdi + 8], eax
    0xC7, 0x47, 0x0C, 0x00, 0x00, 0x00, 0x00,               // mov dword [rdi + 12], 0
    0xC3,                                                   // ret
    0x53,                                                   // record: push rbx
    0x8B, 0x1C, 0x25, 0x08, 0x70, 0x00, 0x00,               // mov ebx, dword [0x7008]
    0x88, 0x83, 0x00, 0x70, 0x00, 0x00,                     // mov byte [0x7000 + rbx], al
    0xFF, 0x04, 0x25, 0x08, 0x70, 0x00, 0x00,               // inc dword [0x7008]
    0x5B,                                                   // pop rbx
    0xC3,                                                   // ret
    0x50,                                                   // eoi: push rax
    0x51,                                                   // push rcx
    0x52,                                                   // push rdx
    0xB9, 0x0B, 0x08, 0x00, 0x00,                           // mov ecx, 0x80B
    0x31, 0xC0,                                             // xor eax, eax
    0x31, 0xD2,                                             // xor edx, edx
    0x0F, 0x30,                                             // wrmsr
    0x5A,                                                   // pop rdx
    0x59,                                                   // pop rcx
    0x58,                                                   // pop rax
    0xC3,                                                   // ret
    0x50,                                                   // h50: push rax
    0x51,                                                   // push rcx
    0x52,                                                   // push rdx
    0xB0, 0x50,                                             // mov al, 0x50
    0xE8, 0xCD, 0xFF, 0xFF, 0xFF,                           // call record
    0xB9, 0x12, 0x08, 0x00, 0x00,                           // mov ecx, 0x812 ; ISR, vectors 0x40-0x5F: 0x50 in service
    0x0F, 0x32,                                             // rdmsr
    0x89, 0x04, 0x25, 0x14, 0x70, 0x00, 0x00,               // mov dword [0x7014], eax
    0xE8, 0xD1, 0xFF, 0xFF, 0xFF,                           // call eoi
    0x5A,                                                   // pop rdx
    0x59,                                                   // pop rcx
    0x58,                                                   // pop rax
    0x48, 0xCF,                                             // iretq
    0x50,                                                   // h30: push rax
    0x51,                                                   // push rcx
    0x52,                                                   // push rdx
    0xB0, 0x30,                                             // mov al, 0x30
    0xE8, 0xAB, 0xFF, 0xFF, 0xFF,                           // call record
    0xB9, 0x3F, 0x08, 0x00, 0x00,                           // mov ecx, 0x83F ; SELF_IPI 0x70: class 7 over the class 3 in service
    0x31, 0xD2,                                             // xor edx, edx
    0xB8, 0x70, 0x00, 0x00, 0x00,                           // mov eax, 0x70
    0x0F, 0x30,                                             // wrmsr
    0xFB,                                                   // sti ; taken here, the handler nested
    0x90,                                                   // nop
    0x90,                                                   // nop
    0xFA,                                                   // cli
    0xB0, 0x31,                                             // mov al, 0x31 ; back in 0x30's handler after 0x70's
    0xE8, 0x92, 0xFF, 0xFF, 0xFF,                           // call record
    0xE8, 0xA4, 0xFF, 0xFF, 0xFF,                           // call eoi
    0x5A,                                                   // pop rdx
    0x59,                                                   // pop rcx
    0x58,                                                   // pop rax
    0x48, 0xCF,                                             // iretq
    0x50,                                                   // h70: push rax
    0x51,                                                   // push rcx
    0x52,                                                   // push rdx
    0xB0, 0x70,                                             // mov al, 0x70
    0xE8, 0x7E, 0xFF, 0xFF, 0xFF,                           // call record
    0xB9, 0x11, 0x08, 0x00, 0x00,                           // mov ecx, 0x811 ; ISR, vectors 0x20-0x3F: 0x30 in service beneath
    0x0F, 0x32,                                             // rdmsr
    0x89, 0x04, 0x25, 0x18, 0x70, 0x00, 0x00,               // mov dword [0x7018], eax
    0xB9, 0x13, 0x08, 0x00, 0x00,                           // mov ecx, 0x813 ; ISR, vectors 0x60-0x7F: 0x70 itself
    0x0F, 0x32,                                             // rdmsr
    0x89, 0x04, 0x25, 0x1C, 0x70, 0x00, 0x00,               // mov dword [0x701C], eax
    0xE8, 0x74, 0xFF, 0xFF, 0xFF,                           // call eoi ; ends 0x70, the highest; 0x30 stays in service
    0x5A,                                                   // pop rdx
    0x59,                                                   // pop rcx
    0x58,                                                   // pop rax
    0x48, 0xCF,                                             // iretq
    0x50,                                                   // h41: push rax
    0x52,                                                   // push rdx
    0xFF, 0x04, 0x25, 0x24, 0x70, 0x00, 0x00,               // inc dword [0x7024]
    0xB8, 0x00, 0x00, 0xC0, 0xFE,                           // mov eax, 0xFEC00000
    0xC7, 0x00, 0x18, 0x00, 0x00, 0x00,                     // mov dword [rax], 0x18
    0x8B, 0x50, 0x10,                                       // mov edx, dword [rax + 0x10] ; the entry in service: remote IRR set
    0x89, 0x14, 0x25, 0x28, 0x70, 0x00, 0x00,               // mov dword [0x7028], edx
    0x83, 0x3C, 0x25, 0x24, 0x70, 0x00, 0x00, 0x03,         // cmp dword [0x7024], 3
    0x72, 0x05,                                             // jb .eoi
    0x66, 0xBA, 0xFA, 0x03,                                 // mov dx, 0x3FA ; the third: IIR read, the THR-empty interrupt taken back, the line down
    0xEC,                                                   // in al, dx
    0xE8, 0x3D, 0xFF, 0xFF, 0xFF,                           // .eoi: call eoi ; level-triggered: the IO-APIC hears of it, and sends again while the line is up
    0x5A,                                                   // pop rdx
    0x58,                                                   // pop rax
    0x48, 0xCF,                                             // iretq
    0x0F, 0x07,                                             // idtr: dw 0x70F ; 0x71 gates
    0x00, 0xA0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,         // dq 0xA000
];

/* What the guest leaves at `RESULTS`: its handlers' vectors as they ran, a
 * byte each from +0 (0x31 for 0x30's after 0x70's), and how many at +8; IRR
 * for vectors 0x20-0x3F and 0x40-0x5F while CR8 held them at +0xC and +0x10;
 * ISR for 0x40-0x5F in 0x50's handler at +0x14, for 0x20-0x3F and 0x60-0x7F
 * in 0x70's at +0x18 and +0x1C; the handlers run while CR8 held them at
 * +0x20; the level interrupts taken at +0x24, pin 4's entry as the last
 * handler read it at +0x28 and after at +0x2C; ISR's words or'ed together at
 * the end at +0x30; and 'APIC' at +0x34 once done. */
const APICV_ORDER: u64 = RESULTS;
const APICV_TAKEN: u64 = RESULTS + 0x8;
const APICV_IRR_HELD: [u64; 2] = [RESULTS + 0xC, RESULTS + 0x10];
const APICV_ISR_50: u64 = RESULTS + 0x14;
const APICV_ISR_70: [u64; 2] = [RESULTS + 0x18, RESULTS + 0x1C];
const APICV_WHILE_HELD: u64 = RESULTS + 0x20;
const APICV_LEVELS: u64 = RESULTS + 0x24;
const APICV_IN_SERVICE: u64 = RESULTS + 0x28;
const APICV_AFTER: u64 = RESULTS + 0x2C;
const APICV_ISR_END: u64 = RESULTS + 0x30;
const APICV_DONE: u64 = RESULTS + 0x34;
const APICV_MARK: u32 = u32::from_le_bytes(*b"APIC");
/// The order its handlers ran in.
const APICV_ORDER_WANTED: [u8; 4] = [0x50, 0x30, 0x70, 0x31];
/// Bit 16 of a word of IRR or ISR: 0x30, 0x50 and 0x70 each, in theirs.
const APICV_BIT: u32 = 1 << 16;
/// Pin 4's entry: level-triggered, vector 0x41.
const APICV_LEVEL_ENTRY: u32 = 0x8041;
const APICV_LEVELS_WANTED: u32 = 3;
/// The interrupts it takes: three self-IPIs, three levels.
const APICV_INTERRUPTS: u64 = 6;

const APICV_GUEST: IoGuest =
    IoGuest { name: APICV_NAME, about: APICV_ABOUT, code: APICV_CODE, apicv: true, check: check_apicv };

fn check_apicv(m: &GuestMemory, stopped: &Stopped, stats: &crate::devices::ioapic::Stats, counts: &Counts,
               vapic: bool) -> core::result::Result<String, String>
{
    if !matches!(stopped.stop, GuestStop::Halted { .. }) {
        return Err(String::from("it did not run to its halt"));
    }
    let word = |gpa: u64| m.read_obj::<u32>(gpa).map_err(|e| alloc::format!("guest memory at {:#x}: {}", gpa, e));
    if word(APICV_DONE)? != APICV_MARK {
        return Err(String::from("it never reached its end"));
    }
    let held = word(APICV_WHILE_HELD)?;
    if held != 0 {
        return Err(alloc::format!("{} handlers ran while CR8 held both interrupts back", held));
    }
    let irr = [word(APICV_IRR_HELD[0])?, word(APICV_IRR_HELD[1])?];
    if irr != [APICV_BIT; 2] {
        return Err(alloc::format!("IRR read {:#x} and {:#x} while CR8 held 0x30 and 0x50, not {:#x} each",
                                  irr[0], irr[1], APICV_BIT));
    }
    let taken = word(APICV_TAKEN)?;
    let order = word(APICV_ORDER)?.to_le_bytes();
    if taken != APICV_ORDER_WANTED.len() as u32 || order != APICV_ORDER_WANTED {
        return Err(alloc::format!("its handlers ran {} times, in the order {:02x?}, not {:02x?}",
                                  taken, order, APICV_ORDER_WANTED));
    }
    let isr = [word(APICV_ISR_50)?, word(APICV_ISR_70[0])?, word(APICV_ISR_70[1])?];
    if isr != [APICV_BIT; 3] {
        return Err(alloc::format!("ISR read {:#x} in 0x50's handler and {:#x}, {:#x} in 0x70's, not {:#x} each",
                                  isr[0], isr[1], isr[2], APICV_BIT));
    }
    let levels = word(APICV_LEVELS)?;
    let (in_service, after) = (word(APICV_IN_SERVICE)?, word(APICV_AFTER)?);
    if levels != APICV_LEVELS_WANTED || in_service != APICV_LEVEL_ENTRY | IOAPIC_REMOTE_IRR || after != APICV_LEVEL_ENTRY {
        return Err(alloc::format!("{} levels taken, pin 4's entry {:#x} in service and {:#x} after -- not {}, {:#x} and {:#x}",
                                  levels, in_service, after, APICV_LEVELS_WANTED,
                                  APICV_LEVEL_ENTRY | IOAPIC_REMOTE_IRR, APICV_LEVEL_ENTRY));
    }
    let left = word(APICV_ISR_END)?;
    if left != 0 {
        return Err(alloc::format!("ISR read {:#x} at the end: an EOI lost", left));
    }
    let wanted = u64::from(APICV_LEVELS_WANTED);
    if stats.sent != wanted || stats.level != wanted || stats.eois != wanted || stats.dropped != 0 || stats.untaken != 0 {
        return Err(alloc::format!("the IO-APIC sent {} ({} levels), ended {}, dropped {} and saw {} levels no APIC \
                                   took, not {} each and 0 and 0", stats.sent, stats.level, stats.eois, stats.dropped,
                                  stats.untaken, wanted));
    }
    /* Under virtual-interrupt delivery the host injects none of them and
     * hears of the three level EOIs alone; else it injects all six. */
    let (injected, ended) = if vapic { (0, wanted) } else { (APICV_INTERRUPTS, 0) };
    if counts.apic != injected || counts.eoi_exits != ended || (vapic && counts.vid == 0) || (!vapic && counts.vid != 0) {
        return Err(alloc::format!("the host injected {} of its APIC's interrupts and was stopped after {} EOIs, {} entries \
                                   with virtual-interrupt delivery -- not {} and {}{}", counts.apic, counts.eoi_exits,
                                  counts.vid, injected, ended, if vapic { ", and some" } else { ", and none" }));
    }
    Ok(alloc::format!("CR8 5 held 0x50 and 0x30, both read in IRR; CR8 0 let 0x50 in, then 0x30 with 0x70 nested in \
                       its handler, ISR showing each in service; three levels from the IO-APIC, sent again at each EOI \
                       while the line stayed up; nothing left in service -- {}",
                      if vapic {
                          "the CPU delivered all six itself and took their EOIs, stopping the guest after the three \
                           level-triggered ones for the IO-APIC"
                      } else {
                          "the host injected all six"
                      }))
}

/* ---- pveoi: an EOI through a word in the guest's memory, KVM's PV EOI ---- */

/* The pveoi guest: the ioapic guest's machine, its first CPU's local APIC
 * taken to x2APIC mode, its interrupts injected by the run loop on either
 * backend, and KVM's PV EOI turned on (MSR_KVM_PV_EOI_EN) with its word at
 * 0x7100. Each handler ends its interrupt as Linux's does: the word's bit
 * cleared if it was set -- the host set it before the entry, and does the
 * EOI at the next exit -- and the EOI register written if not. A self-IPI
 * 0x50 alone: the word set, and its EOI through it. A self-IPI 0x30, whose
 * handler sends itself 0x70 and takes it nested: the word not set while 0x70
 * waits -- the handler reads it there, before it lets 0x70 in, for the
 * check -- set for 0x70 once it is in -- and again after each of the two ISR
 * reads in 0x70's handler, which exit -- and 0x70 ended through it; 0x30's
 * own EOI, with no exit since, finds the word clear and writes the
 * register, at whose exit 0x70's EOI is done first and 0x30's after. ISR
 * read whole: nothing in service. PV EOI turned off, and 0x50 once more: the
 * word never set, its EOI the register's. The output of `nasm -f bin`,
 * `bits 64` and `org 0x8000`, its source's comments and labels. */
const PVEOI_NAME: &str = "pveoi";
const PVEOI_ABOUT: &str = "KVM's PV EOI -- an EOI through a word in the guest's memory, done by the host at the \
                           next exit: alone, nested beneath an EOI by the register, and turned off";

const PVEOI_CODE: &[u8] = &[
    0x48, 0x8D, 0x05, 0x5D, 0x01, 0x00, 0x00,               // start: lea rax, [rel h30] ; gate 0x30: takes 0x70 nested, then ends itself by the MSR
    0xBF, 0x00, 0xA3, 0x00, 0x00,                           // mov edi, 0xA300
    0xE8, 0xDA, 0x00, 0x00, 0x00,                           // call gate
    0x48, 0x8D, 0x05, 0x3C, 0x01, 0x00, 0x00,               // lea rax, [rel h50] ; gate 0x50: a self-IPI alone
    0xBF, 0x00, 0xA5, 0x00, 0x00,                           // mov edi, 0xA500
    0xE8, 0xC9, 0x00, 0x00, 0x00,                           // call gate
    0x48, 0x8D, 0x05, 0x76, 0x01, 0x00, 0x00,               // lea rax, [rel h70] ; gate 0x70: nested over 0x30
    0xBF, 0x00, 0xA7, 0x00, 0x00,                           // mov edi, 0xA700
    0xE8, 0xB8, 0x00, 0x00, 0x00,                           // call gate
    0x0F, 0x01, 0x1D, 0x95, 0x01, 0x00, 0x00,               // lidt [rel idtr]
    0xB9, 0x1B, 0x00, 0x00, 0x00,                           // mov ecx, 0x1B ; IA32_APIC_BASE: firmware left xAPIC mode, the machine having an IO-APIC
    0x0F, 0x32,                                             // rdmsr
    0x0D, 0x00, 0x04, 0x00, 0x00,                           // or eax, 0x400 ; EXTD: x2APIC mode, its registers MSRs from here
    0x0F, 0x30,                                             // wrmsr
    0xB9, 0x0F, 0x08, 0x00, 0x00,                           // mov ecx, 0x80F ; SVR: on
    0x31, 0xD2,                                             // xor edx, edx
    0xB8, 0xFF, 0x01, 0x00, 0x00,                           // mov eax, 0x1FF
    0x0F, 0x30,                                             // wrmsr
    0xB9, 0x04, 0x4D, 0x56, 0x4B,                           // mov ecx, 0x4B564D04 ; MSR_KVM_PV_EOI_EN: the word at 0x7100, on
    0xB8, 0x01, 0x71, 0x00, 0x00,                           // mov eax, 0x7101
    0x31, 0xD2,                                             // xor edx, edx
    0x0F, 0x30,                                             // wrmsr
    0xB9, 0x3F, 0x08, 0x00, 0x00,                           // mov ecx, 0x83F ; SELF_IPI 0x50: alone -- its EOI the word's
    0xB8, 0x50, 0x00, 0x00, 0x00,                           // mov eax, 0x50
    0xFB,                                                   // sti
    0x90,                                                   // nop
    0x0F, 0x30,                                             // wrmsr
    0x90,                                                   // nop
    0xFA,                                                   // cli
    0xB9, 0x3F, 0x08, 0x00, 0x00,                           // mov ecx, 0x83F ; SELF_IPI 0x30: whose handler takes 0x70 nested
    0xB8, 0x30, 0x00, 0x00, 0x00,                           // mov eax, 0x30
    0xFB,                                                   // sti
    0x90,                                                   // nop
    0x0F, 0x30,                                             // wrmsr
    0x90,                                                   // nop
    0x90,                                                   // nop
    0xFA,                                                   // cli
    0xE8, 0x4B, 0x00, 0x00, 0x00,                           // call isr_all
    0x89, 0x1C, 0x25, 0x18, 0x70, 0x00, 0x00,               // mov dword [0x7018], ebx ; ISR after: nothing in service
    0xB9, 0x04, 0x4D, 0x56, 0x4B,                           // mov ecx, 0x4B564D04 ; MSR_KVM_PV_EOI_EN: off
    0x31, 0xC0,                                             // xor eax, eax
    0x31, 0xD2,                                             // xor edx, edx
    0x0F, 0x30,                                             // wrmsr
    0xB9, 0x3F, 0x08, 0x00, 0x00,                           // mov ecx, 0x83F ; SELF_IPI 0x50 again: the word never set, its EOI the MSR's
    0xB8, 0x50, 0x00, 0x00, 0x00,                           // mov eax, 0x50
    0xFB,                                                   // sti
    0x90,                                                   // nop
    0x0F, 0x30,                                             // wrmsr
    0x90,                                                   // nop
    0xFA,                                                   // cli
    0x8B, 0x04, 0x25, 0x00, 0x71, 0x00, 0x00,               // mov eax, dword [0x7100]
    0x89, 0x04, 0x25, 0x24, 0x70, 0x00, 0x00,               // mov dword [0x7024], eax ; the word after: clear
    0xE8, 0x16, 0x00, 0x00, 0x00,                           // call isr_all
    0x89, 0x1C, 0x25, 0x28, 0x70, 0x00, 0x00,               // mov dword [0x7028], ebx ; ISR at the end: nothing in service
    0xC7, 0x04, 0x25, 0x2C, 0x70, 0x00, 0x00, 0x50, 0x56, 0x45, 0x4F, // mov dword [0x702C], 0x4F455650 ; 'PVEO'
    0xFA,                                                   // .dead: cli
    0xF4,                                                   // hlt
    0xEB, 0xFC,                                             // jmp .dead
    0x31, 0xDB,                                             // isr_all: xor ebx, ebx ; ISR, all eight words or'd into EBX
    0xB9, 0x10, 0x08, 0x00, 0x00,                           // mov ecx, 0x810
    0x0F, 0x32,                                             // .isr: rdmsr
    0x09, 0xC3,                                             // or ebx, eax
    0xFF, 0xC1,                                             // inc ecx
    0x81, 0xF9, 0x18, 0x08, 0x00, 0x00,                     // cmp ecx, 0x818
    0x72, 0xF2,                                             // jb .isr
    0xC3,                                                   // ret
    0x66, 0x89, 0x07,                                       // gate: mov word [rdi], ax
    0x66, 0xC7, 0x47, 0x02, 0x08, 0x00,                     // mov word [rdi + 2], 0x08
    0x66, 0xC7, 0x47, 0x04, 0x00, 0x8E,                     // mov word [rdi + 4], 0x8E00
    0x48, 0xC1, 0xE8, 0x10,                                 // shr rax, 16
    0x66, 0x89, 0x47, 0x06,                                 // mov word [rdi + 6], ax
    0x48, 0xC1, 0xE8, 0x10,                                 // shr rax, 16
    0x89, 0x47, 0x08,                                       // mov dword [rdi + 8], eax
    0xC7, 0x47, 0x0C, 0x00, 0x00, 0x00, 0x00,               // mov dword [rdi + 12], 0
    0xC3,                                                   // ret
    0x53,                                                   // record: push rbx
    0x8B, 0x1C, 0x25, 0x08, 0x70, 0x00, 0x00,               // mov ebx, dword [0x7008]
    0x88, 0x83, 0x00, 0x70, 0x00, 0x00,                     // mov byte [0x7000 + rbx], al
    0xFF, 0x04, 0x25, 0x08, 0x70, 0x00, 0x00,               // inc dword [0x7008]
    0x5B,                                                   // pop rbx
    0xC3,                                                   // ret
    0x0F, 0xBA, 0x34, 0x25, 0x00, 0x71, 0x00, 0x00, 0x00,   // eoi: btr dword [0x7100], 0 ; Linux's PV EOI: the word's bit taken, the EOI done by the host
    0x73, 0x08,                                             // jnc .msr
    0xFF, 0x04, 0x25, 0x1C, 0x70, 0x00, 0x00,               // inc dword [0x701C]
    0xC3,                                                   // ret
    0x50,                                                   // .msr: push rax ; or else the EOI register, an exit
    0x51,                                                   // push rcx
    0x52,                                                   // push rdx
    0xB9, 0x0B, 0x08, 0x00, 0x00,                           // mov ecx, 0x80B
    0x31, 0xC0,                                             // xor eax, eax
    0x31, 0xD2,                                             // xor edx, edx
    0x0F, 0x30,                                             // wrmsr
    0x5A,                                                   // pop rdx
    0x59,                                                   // pop rcx
    0x58,                                                   // pop rax
    0xFF, 0x04, 0x25, 0x20, 0x70, 0x00, 0x00,               // inc dword [0x7020]
    0xC3,                                                   // ret
    0x50,                                                   // h50: push rax
    0xB0, 0x50,                                             // mov al, 0x50
    0xE8, 0xB5, 0xFF, 0xFF, 0xFF,                           // call record
    0xE8, 0xC7, 0xFF, 0xFF, 0xFF,                           // call eoi
    0x58,                                                   // pop rax
    0x48, 0xCF,                                             // iretq
    0x50,                                                   // h30: push rax
    0x51,                                                   // push rcx
    0x52,                                                   // push rdx
    0xB0, 0x30,                                             // mov al, 0x30
    0xE8, 0xA3, 0xFF, 0xFF, 0xFF,                           // call record
    0xB9, 0x3F, 0x08, 0x00, 0x00,                           // mov ecx, 0x83F ; SELF_IPI 0x70: class 7 over the class 3 in service
    0x31, 0xD2,                                             // xor edx, edx
    0xB8, 0x70, 0x00, 0x00, 0x00,                           // mov eax, 0x70
    0x0F, 0x30,                                             // wrmsr
    0x8B, 0x04, 0x25, 0x00, 0x71, 0x00, 0x00,               // mov eax, dword [0x7100] ; the word, 0x70 waiting in IRR
    0x89, 0x04, 0x25, 0x30, 0x70, 0x00, 0x00,               // mov dword [0x7030], eax ; for the check: not set
    0xFB,                                                   // sti ; taken here, the handler nested
    0x90,                                                   // nop
    0x90,                                                   // nop
    0xFA,                                                   // cli
    0xB0, 0x31,                                             // mov al, 0x31 ; back in 0x30's handler after 0x70's
    0xE8, 0x7C, 0xFF, 0xFF, 0xFF,                           // call record
    0xE8, 0x8E, 0xFF, 0xFF, 0xFF,                           // call eoi ; the word clear: an exit, at which 0x70's EOI is done first
    0x5A,                                                   // pop rdx
    0x59,                                                   // pop rcx
    0x58,                                                   // pop rax
    0x48, 0xCF,                                             // iretq
    0x50,                                                   // h70: push rax
    0x51,                                                   // push rcx
    0x52,                                                   // push rdx
    0xB0, 0x70,                                             // mov al, 0x70
    0xE8, 0x68, 0xFF, 0xFF, 0xFF,                           // call record
    0xB9, 0x11, 0x08, 0x00, 0x00,                           // mov ecx, 0x811 ; ISR, vectors 0x20-0x3F: 0x30 in service beneath
    0x0F, 0x32,                                             // rdmsr
    0x89, 0x04, 0x25, 0x10, 0x70, 0x00, 0x00,               // mov dword [0x7010], eax
    0xB9, 0x13, 0x08, 0x00, 0x00,                           // mov ecx, 0x813 ; ISR, vectors 0x60-0x7F: 0x70 itself
    0x0F, 0x32,                                             // rdmsr
    0x89, 0x04, 0x25, 0x14, 0x70, 0x00, 0x00,               // mov dword [0x7014], eax
    0xE8, 0x5E, 0xFF, 0xFF, 0xFF,                           // call eoi ; the word set again after each read: ended by it
    0x5A,                                                   // pop rdx
    0x59,                                                   // pop rcx
    0x58,                                                   // pop rax
    0x48, 0xCF,                                             // iretq
    0x0F, 0x07,                                             // idtr: dw 0x70F ; 0x71 gates
    0x00, 0xA0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,         // dq 0xA000
];

const PVEOI_ORDER: u64 = RESULTS;
const PVEOI_TAKEN: u64 = RESULTS + 0x8;
const PVEOI_ISR_30: u64 = RESULTS + 0x10;
const PVEOI_ISR_70: u64 = RESULTS + 0x14;
const PVEOI_ISR_MID: u64 = RESULTS + 0x18;
const PVEOI_BY_WORD: u64 = RESULTS + 0x1C;
const PVEOI_BY_REGISTER: u64 = RESULTS + 0x20;
const PVEOI_WORD_AFTER: u64 = RESULTS + 0x24;
const PVEOI_ISR_END: u64 = RESULTS + 0x28;
const PVEOI_DONE: u64 = RESULTS + 0x2C;
/// The word as 0x30's handler finds it right after sending itself 0x70:
/// with 0x70 waiting in IRR, an EOI through the word would end 0x30 and
/// leave 0x70 unseen until an exit -- the host must not have set it.
const PVEOI_WORD_PENDING: u64 = RESULTS + 0x30;
const PVEOI_MARK: u32 = u32::from_le_bytes(*b"PVEO");
/// The order its handlers ran in.
const PVEOI_ORDER_WANTED: [u8; 5] = [0x50, 0x30, 0x70, 0x31, 0x50];
/// Bit 16 of a word of ISR: 0x30 and 0x70 each, in theirs.
const PVEOI_BIT: u32 = 1 << 16;
/// EOIs through the word -- 0x50's first, 0x70's -- and by the register --
/// 0x30's, and 0x50's with PV EOI off.
const PVEOI_BY_WORD_WANTED: u32 = 2;
const PVEOI_BY_REGISTER_WANTED: u32 = 2;
/// The interrupts it takes: four self-IPIs, each injected by the host.
const PVEOI_INTERRUPTS: u64 = 4;

const PVEOI_GUEST: IoGuest =
    IoGuest { name: PVEOI_NAME, about: PVEOI_ABOUT, code: PVEOI_CODE, apicv: false, check: check_pveoi };

fn check_pveoi(m: &GuestMemory, stopped: &Stopped, _stats: &crate::devices::ioapic::Stats, counts: &Counts,
               _vapic: bool) -> core::result::Result<String, String>
{
    if !matches!(stopped.stop, GuestStop::Halted { .. }) {
        return Err(String::from("it did not run to its halt"));
    }
    let word = |gpa: u64| m.read_obj::<u32>(gpa).map_err(|e| alloc::format!("guest memory at {:#x}: {}", gpa, e));
    if word(PVEOI_DONE)? != PVEOI_MARK {
        return Err(String::from("it never reached its end"));
    }
    let taken = word(PVEOI_TAKEN)?;
    let order = m.read_obj::<u64>(PVEOI_ORDER).map_err(|e| alloc::format!("guest memory: {}", e))?.to_le_bytes();
    if taken != PVEOI_ORDER_WANTED.len() as u32 || order[..PVEOI_ORDER_WANTED.len()] != PVEOI_ORDER_WANTED {
        return Err(alloc::format!("its handlers ran {} times, in the order {:02x?}, not {:02x?}",
                                  taken, &order[..PVEOI_ORDER_WANTED.len()], PVEOI_ORDER_WANTED));
    }
    let isr = [word(PVEOI_ISR_30)?, word(PVEOI_ISR_70)?];
    if isr != [PVEOI_BIT; 2] {
        return Err(alloc::format!("ISR read {:#x} and {:#x} in 0x70's handler, not {:#x} each: 0x30 and 0x70 in \
                                   service", isr[0], isr[1], PVEOI_BIT));
    }
    let (mid, end) = (word(PVEOI_ISR_MID)?, word(PVEOI_ISR_END)?);
    if mid != 0 || end != 0 {
        return Err(alloc::format!("ISR read {:#x} after the nested pair and {:#x} at the end: an EOI lost", mid, end));
    }
    let (by_word, by_register) = (word(PVEOI_BY_WORD)?, word(PVEOI_BY_REGISTER)?);
    if by_word != PVEOI_BY_WORD_WANTED || by_register != PVEOI_BY_REGISTER_WANTED {
        return Err(alloc::format!("{} EOIs through the word and {} by the register, not {} and {}", by_word,
                                  by_register, PVEOI_BY_WORD_WANTED, PVEOI_BY_REGISTER_WANTED));
    }
    if word(PVEOI_WORD_PENDING)? & 1 != 0 {
        return Err(String::from("the word was set while 0x70 waited in IRR, 0x30 in service: an EOI through it \
                                 would have left 0x70 unseen"));
    }
    if word(PVEOI_WORD_AFTER)? & 1 != 0 {
        return Err(String::from("the word was set with PV EOI off"));
    }
    if counts.apic != PVEOI_INTERRUPTS || counts.pv_eoi != u64::from(PVEOI_BY_WORD_WANTED) || counts.vid != 0 {
        return Err(alloc::format!("the host injected {} interrupts, did {} EOIs for the word and {} entries with \
                                   virtual-interrupt delivery -- not {}, {} and none", counts.apic, counts.pv_eoi,
                                  counts.vid, PVEOI_INTERRUPTS, PVEOI_BY_WORD_WANTED));
    }
    Ok(String::from("0x50 alone ended through the word, its EOI the host's at the next exit; 0x70, nested over \
                     0x30, through it too, the word read clear while 0x70 waited in IRR, and 0x30's own EOI by the \
                     register after, whose exit did 0x70's first; nothing left in service; with PV EOI off, 0x50 \
                     by the register, the word never set -- 2 EOIs through the word, 2 by the register"))
}

/* ---- kgs: a guest's swapgs, kept across the exits the world switch answers ---- */

/* The kgs guest: the smp guest's machine -- its local APICs in x2APIC mode
 * from the start -- its first CPU alone running, the second never started.
 * It puts K in KERNEL_GS_BASE and G in the GS base, both straight into the
 * CPU, which lets a guest's own bases through; stops for a CPUID, which the
 * run loop takes whole; and runs `swapgs`: the GS base K, KERNEL_GS_BASE G.
 * Then 64 rounds of a fixed IPI to the second CPU and a write of its TSC
 * deadline -- each an exit the world switch answers itself where it can
 * (`run::FastMsr`), entering the guest again at once -- `swapgs` back, and
 * both registers read. VT-x loads KERNEL_GS_BASE from a list at every
 * entry, and an entry made past an exit the world switch answered loaded it
 * from the last full exit -- K, where the guest had G: its `swapgs` undone,
 * and the GS base read back K. AMD-V moves it with `vmsave` and `vmload`.
 * The output of `nasm -f bin`, `bits 64` and `org 0x8000`, its source's
 * comments and labels. */
const KGS_NAME: &str = "kgs";
const KGS_ABOUT: &str = "KERNEL_GS_BASE as the guest's swapgs left it, across exits the world switch answers itself";

const KGS_CODE: &[u8] = &[
    0xB9, 0x02, 0x01, 0x00, 0xC0,                           // start: mov ecx, 0xC0000102 ; KERNEL_GS_BASE <- K, straight to the CPU
    0xB8, 0x00, 0x53, 0x47, 0x4B,                           // mov eax, 0x4B475300
    0xBA, 0x00, 0x7F, 0x00, 0x00,                           // mov edx, 0x00007F00
    0x0F, 0x30,                                             // wrmsr
    0xB9, 0x01, 0x01, 0x00, 0xC0,                           // mov ecx, 0xC0000101 ; GS base <- G
    0xB8, 0x00, 0x53, 0x53, 0x47,                           // mov eax, 0x47535300
    0xBA, 0x00, 0x7E, 0x00, 0x00,                           // mov edx, 0x00007E00
    0x0F, 0x30,                                             // wrmsr
    0x31, 0xC0,                                             // xor eax, eax ; an exit the run loop takes whole: K read back into its shadow
    0x0F, 0xA2,                                             // cpuid
    0x0F, 0x01, 0xF8,                                       // swapgs ; GS base K, KERNEL_GS_BASE G
    0xBB, 0x40, 0x00, 0x00, 0x00,                           // mov ebx, ROUNDS ; 64
    0xB9, 0x30, 0x08, 0x00, 0x00,                           // again: mov ecx, 0x830 ; x2APIC ICR: a fixed IPI to the other CPU, which never started
    0xB8, 0x40, 0x00, 0x00, 0x00,                           // mov eax, 0x40
    0xBA, 0x01, 0x00, 0x00, 0x00,                           // mov edx, 1
    0x0F, 0x30,                                             // wrmsr ; an exit the world switch answers itself
    0xB9, 0xE0, 0x06, 0x00, 0x00,                           // mov ecx, 0x6E0 ; the TSC deadline, 0: one too, where the host knows its TSC's rate
    0x31, 0xC0,                                             // xor eax, eax
    0x31, 0xD2,                                             // xor edx, edx
    0x0F, 0x30,                                             // wrmsr
    0xFF, 0xCB,                                             // dec ebx
    0x75, 0xE0,                                             // jnz again
    0x0F, 0x01, 0xF8,                                       // swapgs ; GS base G again, KERNEL_GS_BASE K
    0xB9, 0x01, 0x01, 0x00, 0xC0,                           // mov ecx, 0xC0000101
    0x0F, 0x32,                                             // rdmsr
    0x89, 0x04, 0x25, 0x00, 0x70, 0x00, 0x00,               // mov [abs KGS_GS], eax ; 0x7000
    0x89, 0x14, 0x25, 0x04, 0x70, 0x00, 0x00,               // mov [abs KGS_GS + 4], edx
    0xB9, 0x02, 0x01, 0x00, 0xC0,                           // mov ecx, 0xC0000102
    0x0F, 0x32,                                             // rdmsr
    0x89, 0x04, 0x25, 0x08, 0x70, 0x00, 0x00,               // mov [abs KGS_KERNEL], eax ; 0x7008
    0x89, 0x14, 0x25, 0x0C, 0x70, 0x00, 0x00,               // mov [abs KGS_KERNEL + 4], edx
    0xC7, 0x04, 0x25, 0x10, 0x70, 0x00, 0x00,               // mov dword [abs KGS_DONE], 0x2153474B ; 0x7010, "KGS!"
    0x4B, 0x47, 0x53, 0x21,
    0xFA,                                                   // cli
    0xF4,                                                   // hlt
];

/// The second CPU's code, which nothing starts: `cli; hlt` in real mode.
const KGS_AP_CODE: &[u8] = &[0xFA, 0xF4];

/// Where it leaves the GS base and KERNEL_GS_BASE it read at its end, and
/// its mark that it got there.
const KGS_GS: u64 = RESULTS;
const KGS_KERNEL: u64 = RESULTS + 0x8;
const KGS_DONE: u64 = RESULTS + 0x10;
const KGS_MARK: u32 = u32::from_le_bytes(*b"KGS!");
/// What it puts in KERNEL_GS_BASE and in the GS base before its first
/// `swapgs`, and so what each has to hold after its second.
const KGS_KERNEL_WANTED: u64 = 0x0000_7F00_4B47_5300;
const KGS_GS_WANTED: u64 = 0x0000_7E00_4753_5300;
/// Its writes: an IPI and a TSC deadline a round.
const KGS_WRITES: u64 = 128;

const KGS_GUEST: SmpGuest =
    SmpGuest { name: KGS_NAME, about: KGS_ABOUT, bsp: KGS_CODE, ap: KGS_AP_CODE, apicv: false, check: check_kgs };

fn check_kgs(m: &GuestMemory, stopped: &Stopped, counts: &[Counts; 2], _posted: (u64, u64), _by_cpu: bool)
    -> core::result::Result<String, String>
{
    if !matches!(stopped.stop, GuestStop::Halted { .. }) {
        return Err(String::from("it did not run to its halt"));
    }
    let word = |gpa: u64| m.read_obj::<u32>(gpa).map_err(|e| alloc::format!("guest memory at {:#x}: {}", gpa, e));
    let quad = |gpa: u64| m.read_obj::<u64>(gpa).map_err(|e| alloc::format!("guest memory at {:#x}: {}", gpa, e));
    if word(KGS_DONE)? != KGS_MARK {
        return Err(String::from("it never reached its end"));
    }
    let (gs, kernel) = (quad(KGS_GS)?, quad(KGS_KERNEL)?);
    if (gs, kernel) != (KGS_GS_WANTED, KGS_KERNEL_WANTED) {
        return Err(alloc::format!("after its swapgs, its writes and its swapgs back the GS base reads {:#x} and \
                                   KERNEL_GS_BASE {:#x}, not {:#x} and {:#x}: an entry undid its swapgs",
                                  gs, kernel, KGS_GS_WANTED, KGS_KERNEL_WANTED));
    }
    /* Not one write answered in the world switch is a guest that looked at
     * nothing this is about -- but on AMD-V without next-RIP save, whose
     * world switch answers none (it cannot step past what it has not
     * decoded): QEMU's TCG, where `vmload` moves the register anyway. */
    let answers = match hvarch::x86::Caps::probe().detail {
        hvarch::x86::Detail::Svm(svm) => svm.has(hvarch::x86::svm::NRIP_SAVE),
        _ => true,
    };
    if counts[0].answered == 0 && answers {
        return Err(alloc::format!("none of its {} writes was answered in the world switch", KGS_WRITES));
    }
    if counts[0].answered == 0 {
        return Ok(String::from("no next-RIP save, so none of its writes answered in the world switch -- and the GS \
                                base and KERNEL_GS_BASE as its swapgs left them"));
    }
    Ok(alloc::format!("{} of its {} writes of the ICR and the TSC deadline answered in the world switch; the GS \
                       base and KERNEL_GS_BASE as its swapgs left them", counts[0].answered, KGS_WRITES))
}

/* ---- cache: CR0's cache bits, the guest's and never the host's ---- */

/* The cache guest: the IO-APIC's machine, its first CPU alone running. It
 * sets CR0.CD and CR0.NW -- its caches' fill off, and their write-through
 * -- reads CR0 back, and halts with both left set. It has to read back what
 * it wrote, and no CPU of the host may have either bit after it: a VM exit
 * puts neither back from the host's CR0, so under VT-x a guest's own write
 * of CD, let through, left the host's CPU with its caches no longer filling
 * for good (`hvarch::x86::vmx::CR0_CACHE_BITS`). AMD-V's exit puts the
 * host's CR0 back whole. The output of `nasm -f bin`, `bits 64` and
 * `org 0x8000`. */
const CACHE_NAME: &str = "cache";
const CACHE_ABOUT: &str = "CR0.CD and CR0.NW set by the guest and left so: what it reads back, and no host CPU's own";

const CACHE_CODE: &[u8] = &[
    0x0F, 0x20, 0xC0,                                       // start: mov rax, cr0
    0x0D, 0x00, 0x00, 0x00, 0x60,                           // or eax, 0x60000000 ; CD and NW: the caches' fill off, write-through off
    0x0F, 0x22, 0xC0,                                       // mov cr0, rax
    0x0F, 0x20, 0xC3,                                       // mov rbx, cr0 ; read back: what it wrote
    0x48, 0x89, 0x1C, 0x25, 0x00, 0x70, 0x00, 0x00,         // mov [abs CACHE_READ], rbx ; 0x7000
    0xC7, 0x04, 0x25, 0x08, 0x70, 0x00, 0x00,               // mov dword [abs CACHE_DONE], 0x21454843 ; 0x7008, "CHE!"
    0x43, 0x48, 0x45, 0x21,
    0xFA,                                                   // cli ; and left so: the host's CPU has to have neither
    0xF4,                                                   // hlt
];

/// Where it leaves the CR0 it read back, and its mark that it got there.
const CACHE_READ: u64 = RESULTS;
const CACHE_DONE: u64 = RESULTS + 0x8;
const CACHE_MARK: u32 = u32::from_le_bytes(*b"CHE!");
/// CR0.NW and CR0.CD.
const CACHE_BITS: u64 = 1 << 29 | 1 << 30;

const CACHE_GUEST: IoGuest =
    IoGuest { name: CACHE_NAME, about: CACHE_ABOUT, code: CACHE_CODE, apicv: false, check: check_cache };

/// The host CPUs whose own CR0 has CD or NW set, a bit a CPU: each asked on
/// itself, the guest's among them wherever its task ran.
fn host_cache_bits_set() -> CpuSet {
    use core::sync::atomic::{AtomicBool, Ordering};
    fn look(seen: &AtomicBool) {
        seen.store(hvarch::x86::cpu::read_cr0() & CACHE_BITS != 0, Ordering::Relaxed);
    }
    let mut set = CpuSet::EMPTY;
    for cpu in kcore::cpu::online_mask().iter() {
        let seen = AtomicBool::new(false);
        if kcore::cpu::run_on_with(cpu, &seen, look) && seen.load(Ordering::Relaxed) {
            set |= CpuSet::one(cpu as usize);
        }
    }
    set
}

fn check_cache(m: &GuestMemory, stopped: &Stopped, _stats: &crate::devices::ioapic::Stats, _counts: &Counts,
               _vapic: bool) -> core::result::Result<String, String>
{
    if !matches!(stopped.stop, GuestStop::Halted { .. }) {
        return Err(String::from("it did not run to its halt"));
    }
    let done = m.read_obj::<u32>(CACHE_DONE).map_err(|e| alloc::format!("guest memory: {}", e))?;
    if done != CACHE_MARK {
        return Err(String::from("it never reached its end"));
    }
    let read = m.read_obj::<u64>(CACHE_READ).map_err(|e| alloc::format!("guest memory: {}", e))?;
    if read & CACHE_BITS != CACHE_BITS {
        return Err(alloc::format!("it read CR0 back as {:#x}, without the CD and NW it wrote", read));
    }
    let set = host_cache_bits_set();
    if !set.is_empty() {
        return Err(alloc::format!("the host's own CR0 has CD or NW on cpu(s) {:#x} after it: the guest's write \
                                   reached the CPU's", set));
    }
    Ok(alloc::format!("it read CR0 back as {:#x}, CD and NW as it wrote them, and no host CPU's own CR0 has \
                       either", read))
}

/* ---- debug: a guest's own #DB given back to it ---- */

const DEBUG_NAME: &str = "debug";
const DEBUG_ABOUT: &str = "a single step and an int1, each a #DB of the guest's own: intercepted, and given back \
                           to its handler by the run loop rather than stopping it";

/* A Linux guest's CPU, one, in long mode with an IDT of its own: TF set by
 * POPFQ, a NOP single-stepped -- a #DB after it, DR6.BS set -- and an ICEBP
 * (`int1`) -- a #DB after it too, no DR6 bit of its own. Its handler counts
 * each and keeps DR6 and where it returns to, clears TF in the frame and DR6
 * for the next, and the guest leaves its mark and halts. Assembled from
 * this source with clang, the offsets in the comments its listing's. */
const DEBUG_CODE: &[u8] = &[
    0x48, 0x8D, 0x05, 0x52, 0x00, 0x00, 0x00,               // 00: lea rax, [rip + db] ; gate 1, #DB
    0xBF, 0x10, 0xA0, 0x00, 0x00,                           // 07: mov edi, 0xA010
    0xE8, 0x22, 0x00, 0x00, 0x00,                           // 0c: call gate
    0x0F, 0x01, 0x1D, 0x83, 0x00, 0x00, 0x00,               // 11: lidt [rip + idtr]
    0x9C,                                                   // 18: pushfq
    0x48, 0x81, 0x0C, 0x24, 0x00, 0x01, 0x00, 0x00,         // 19: or qword [rsp], 0x100 ; TF
    0x9D,                                                   // 21: popfq ; set: the trap comes after the next
    0x90,                                                   // 22: nop ; single-stepped: a #DB after it
    0xF1,                                                   // 23: int1 ; a #DB, as a trap, after it
    0xC7, 0x04, 0x25, 0x48, 0x70, 0x00, 0x00,               // 24: mov dword [0x7048], 'DBUG'
    0x44, 0x42, 0x55, 0x47,
    0xFA,                                                   // 2f: cli
    0xF4,                                                   // 30: .dead: hlt
    0xEB, 0xFD,                                             // 31: jmp .dead
    0x66, 0x89, 0x07,                                       // 33: gate: mov word [rdi], ax ; an interrupt gate for rax
    0x66, 0xC7, 0x47, 0x02, 0x08, 0x00,                     // 36: mov word [rdi + 2], 0x08
    0x66, 0xC7, 0x47, 0x04, 0x00, 0x8E,                     // 3c: mov word [rdi + 4], 0x8E00
    0x48, 0xC1, 0xE8, 0x10,                                 // 42: shr rax, 16
    0x66, 0x89, 0x47, 0x06,                                 // 46: mov word [rdi + 6], ax
    0x48, 0xC1, 0xE8, 0x10,                                 // 4a: shr rax, 16
    0x89, 0x47, 0x08,                                       // 4e: mov dword [rdi + 8], eax
    0xC7, 0x47, 0x0C, 0x00, 0x00, 0x00, 0x00,               // 51: mov dword [rdi + 12], 0
    0xC3,                                                   // 58: ret
    0x50,                                                   // 59: db: push rax
    0x53,                                                   // 5a: push rbx
    0x8B, 0x04, 0x25, 0x00, 0x70, 0x00, 0x00,               // 5b: mov eax, dword [0x7000] ; how many so far
    0x83, 0xF8, 0x04,                                       // 62: cmp eax, 4
    0x73, 0x18,                                             // 65: jae .full
    0x0F, 0x21, 0xF3,                                       // 67: mov rbx, dr6
    0x48, 0x89, 0x1C, 0xC5, 0x08, 0x70, 0x00, 0x00,         // 6a: mov qword [0x7008 + rax*8], rbx
    0x48, 0x8B, 0x5C, 0x24, 0x10,                           // 72: mov rbx, qword [rsp + 16] ; where it returns to
    0x48, 0x89, 0x1C, 0xC5, 0x28, 0x70, 0x00, 0x00,         // 77: mov qword [0x7028 + rax*8], rbx
    0xFF, 0x04, 0x25, 0x00, 0x70, 0x00, 0x00,               // 7f: .full: inc dword [0x7000]
    0x48, 0x81, 0x64, 0x24, 0x20, 0xFF, 0xFE, 0xFF, 0xFF,   // 86: and qword [rsp + 32], ~0x100 ; TF off in the frame
    0xBB, 0xF0, 0x0F, 0xFF, 0xFF,                           // 8f: mov ebx, 0xFFFF0FF0
    0x0F, 0x23, 0xF3,                                       // 94: mov dr6, rbx ; for the next
    0x5B,                                                   // 97: pop rbx
    0x58,                                                   // 98: pop rax
    0x48, 0xCF,                                             // 99: iretq
    0x1F, 0x00,                                             // 9b: idtr: dw 0x1F ; two gates
    0x00, 0xA0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,         // dq 0xA000
];

/* What the guest leaves at `RESULTS`: the #DBs its handler took at +0, the
 * DR6 each read at +8 on, where each returned to at +0x28 on, and 'DBUG'
 * at +0x48 once done. */
const DEBUG_COUNT: u64 = RESULTS;
const DEBUG_DR6: u64 = RESULTS + 0x8;
const DEBUG_RETURN: u64 = RESULTS + 0x28;
const DEBUG_DONE: u64 = RESULTS + 0x48;
const DEBUG_MARK: u32 = u32::from_le_bytes(*b"DBUG");
/// Where each #DB returns to: after the stepped NOP, and after the ICEBP.
const DEBUG_STEP_RETURN: u64 = ENTRY + 0x23;
const DEBUG_ICEBP_RETURN: u64 = ENTRY + 0x24;
/// DR6's single-step bit, and its breakpoint bits.
const DR6_BS: u64 = 1 << 14;
const DR6_B0_3: u64 = 0xF;
const DEBUG_BUDGET_MS: u64 = 10_000;

/// One CPU's machine for a guest run through the run loop a Linux guest's
/// go through: `code` at `ENTRY`, in long mode, with the GDT, the TSS and
/// the page table every guest here has, and no IDT until it loads its own.
fn one_cpu_board(m: &GuestMemory, bsp: &mut GuestCpu, code: &[u8]) -> Result<()> {
    let tss_low = TSS_LIMIT | (TSS & 0xFF_FFFF) << 16 | TSS_BUSY_PRESENT << 40 | (TSS >> 24 & 0xFF) << 56;
    let tss_high = TSS >> 32;
    for (i, entry) in [0, GDT_CODE64, GDT_DATA, tss_low, tss_high].iter().enumerate() {
        m.write_obj(GDT + i as u64 * 8, entry)?;
    }
    m.write_obj(PML4, &(PDPT | PTE_P_W))?;
    m.write_obj(PDPT, &(PD_LOW | PTE_P_W))?;
    m.write_obj(PD_LOW, &(PTE_P_W | PTE_LARGE))?;
    m.write(ENTRY, code)?;
    bsp.backend_mut().long_mode(&LongMode {
        entry: ENTRY,
        stack: STACK,
        cr3: PML4,
        gdt: GDT,
        gdt_limit: (GDT_ENTRIES * 8 - 1) as u16,
        idt_limit: NO_IDT,
        code_selector: 0x08,
        data_selector: 0x10,
        tss_selector: 0x18,
        tss: TSS,
    });
    Ok(())
}

/// A guest of one CPU, through the run loop a Linux guest's go through: its
/// name, what it does, its code -- `one_cpu_board`'s machine -- and what it
/// has to have done, by its memory, how it stopped and what it counted.
struct OneCpuGuest {
    name: &'static str,
    about: &'static str,
    code: &'static [u8],
    check: fn(&GuestMemory, &Stopped, &Counts) -> core::result::Result<String, String>,
}

const DEBUG_GUEST: OneCpuGuest =
    OneCpuGuest { name: DEBUG_NAME, about: DEBUG_ABOUT, code: DEBUG_CODE, check: |m, stopped, _| check_debug(m, stopped) };

/// Run a guest of one CPU (`OneCpuGuest`) through the run loop a Linux
/// guest's go through, where what the guest raises of its own -- a #DB, a
/// #UD -- is given back to it.
#[inline(never)]
fn run_one_cpu(machine: &Arc<Machine>, spec: &OneCpuGuest, out: &mut dyn Write) -> bool {
    let _ = writeln!(out, "hv: guest {} -- {}", spec.name, spec.about);
    let fail = |out: &mut dyn Write, why: &str| {
        let _ = writeln!(out, "hv: guest {} FAILED -- {}", spec.name, why);
        false
    };
    let Some(doorbells) = Doorbells::new(1) else { return fail(out, "out of memory") };
    let (guest, mut cpus) = match LinuxGuest::new(machine, MEMORY, false, 1, Arc::new(doorbells), false, false) {
        Ok(made) => made,
        Err(e) => return fail(out, &alloc::format!("could not be made: {}", e)),
    };
    let Some(bsp) = cpus.first_mut() else { return fail(out, "no CPU") };
    if let Err(e) = one_cpu_board(guest.memory(), &mut *bsp, spec.code) {
        return fail(out, &alloc::format!("could not be made: {}", e));
    }
    let start = time::boot_time_ns();
    let deadline = start.saturating_add(DEBUG_BUDGET_MS * kcore::consts::NS_PER_MS);
    let counts = guest.run(&mut *bsp, machine, deadline, &Quiet);
    drop(cpus);
    let ns = time::boot_time_ns().saturating_sub(start);
    let stopped = guest.take_stopped()
        .unwrap_or(Stopped { stop: GuestStop::Requested, cpu: 0, dump: String::new() });
    if let GuestStop::Refused(Refusal::NotOn(cpu)) = stopped.stop {
        let _ = writeln!(out, "hv: guest {} not run -- the extension is not on for cpu {}: hv on first", spec.name, cpu);
        return false;
    }
    let host = guest.cpu_states().first().and_then(|&(_, h)| h);
    match host {
        Some(h) => { let _ = writeln!(out, "  ran on     cpu {}, {} us", h, ns / kcore::consts::NS_PER_US); }
        None => { let _ = writeln!(out, "  ran on     no cpu, {} us", ns / kcore::consts::NS_PER_US); }
    }
    let _ = writeln!(out, "  exits      {}, {} exceptions given back, {} #UD and #GP given", counts.exits,
                     counts.reflected, counts.ud);
    if counts.split_locks != 0 {
        let _ = writeln!(out, "  splitlock  {} split locks stepped past, the host's detection off for each",
                         counts.split_locks);
    }
    let mut says = String::new();
    let _ = describe_stop(&stopped.stop, 1, DEBUG_BUDGET_MS, &mut says);
    let _ = writeln!(out, "  stopped    {}", says);

    match (spec.check)(guest.memory(), &stopped, &counts) {
        Ok(checked) => {
            let _ = writeln!(out, "  checked    {}", checked);
            let _ = writeln!(out, "hv: guest {} ok", spec.name);
            true
        }
        Err(why) => {
            let _ = writeln!(out, "hv: guest {} FAILED -- {}", spec.name, why);
            let _ = writeln!(out, "  cpu {} as it stopped:", stopped.cpu);
            let _ = out.write_str(&stopped.dump);
            false
        }
    }
}

/// Both #DBs reached the guest's handler, the first with DR6.BS and after
/// the stepped NOP, the second with no DR6 bit and after the ICEBP, and the
/// guest ran on to its halt -- under VT-x the DR6 its handler read the
/// host's, put together from what the exit said, and every `mov` of DR6
/// answered by the host.
fn check_debug(m: &GuestMemory, stopped: &Stopped) -> core::result::Result<String, String> {
    let qword = |gpa| m.read_obj::<u64>(gpa).map_err(|e| alloc::format!("its results cannot be read: {}", e));
    let count = m.read_obj::<u32>(DEBUG_COUNT).map_err(|e| alloc::format!("its results cannot be read: {}", e))?;
    if !matches!(stopped.stop, GuestStop::Halted { .. }) {
        return Err(alloc::format!("it did not run to its halt: its handler ran {} times", count));
    }
    let done = m.read_obj::<u32>(DEBUG_DONE).map_err(|e| alloc::format!("its results cannot be read: {}", e))?;
    if done != DEBUG_MARK || count != 2 {
        return Err(alloc::format!("its handler ran {} times, not 2, and its mark is {:#x}", count, done));
    }
    let (step_dr6, step_at) = (qword(DEBUG_DR6)?, qword(DEBUG_RETURN)?);
    if step_dr6 & DR6_BS == 0 || step_at != DEBUG_STEP_RETURN {
        return Err(alloc::format!("the single step's #DB read DR6 {:#x} and returned to {:#x}: wanted BS, and {:#x}",
                                  step_dr6, step_at, DEBUG_STEP_RETURN));
    }
    let (icebp_dr6, icebp_at) = (qword(DEBUG_DR6 + 8)?, qword(DEBUG_RETURN + 8)?);
    if icebp_dr6 & (DR6_BS | DR6_B0_3) != 0 || icebp_at != DEBUG_ICEBP_RETURN {
        return Err(alloc::format!("the ICEBP's #DB read DR6 {:#x} and returned to {:#x}: wanted no step or breakpoint \
                                   bit, and {:#x}", icebp_dr6, icebp_at, DEBUG_ICEBP_RETURN));
    }
    Ok(String::from("both #DBs its own handler's: the single step's with DR6.BS, after the NOP; the ICEBP's with \
                     no bit, after it -- and it ran on to its halt"))
}

/* ---- splitlock: a guest's split locks, and its own alignment check ---- */

const SPLITLOCK_NAME: &str = "splitlock";
const SPLITLOCK_ABOUT: &str = "a hundred locked adds across two cache lines in ring 0, half with CR0.AM and RFLAGS.AC \
                               set, and one in ring 3 with both: where the host detects split locks, each of ring 0's \
                               stepped past with the detection off for it, none given to the guest, and ring 3's the \
                               guest's own alignment check, an #AC to its handler -- then, AC cleared, a split lock \
                               stepped past too";

/* A Linux guest's CPU, one, in long mode with an IDT of its own: gate 17,
 * #AC, and gate 6, #UD. It adds 1 fifty times to the dword at +0x7E of its
 * results, which crosses the cache line at +0x80 -- a split lock each, which
 * the host's detection raises an #AC for at any CPL -- and fifty times more
 * with CR0.AM and RFLAGS.AC set, which check no alignment in ring 0. Then it
 * gives itself ring 3 -- its data and code at GDT entries 5 and 6, 0x2B and
 * 0x33, its page table's three entries the user's too, ring 0's stack in the
 * TSS's RSP0 -- and goes there by IRETQ with AC set, to add 1 once more:
 * unaligned in ring 3 with AM and AC, its own alignment check, an #AC
 * whoever detects split locks. Its handler keeps the first #AC's error code,
 * RIP and CS and counts each -- sixteen, one after another, is a split lock
 * given to it, and it halts -- and returns with AC clear in the frame, to the
 * add again: a split lock alone. A UD2 takes it back to ring 0, whose
 * handler keeps where it came from and leaves its mark. Assembled from this
 * source with nasm, the offsets in the comments its listing's: SUM is +0x7E
 * of `RESULTS`, ROUNDS 50, KERNEL_STACK `STACK`, USER_STACK 0xE000. */
const SPLITLOCK_CODE: &[u8] = &[
    0x48, 0x8D, 0x05, 0xD5, 0x00, 0x00, 0x00,               // 00: start: lea rax, [rel ac] ; gate 17, #AC
    0xBF, 0x10, 0xA1, 0x00, 0x00,                           // 07: mov edi, IDT_BASE + 17 * 16
    0xE8, 0x44, 0x01, 0x00, 0x00,                           // 0c: call gate
    0x48, 0x8D, 0x05, 0x15, 0x01, 0x00, 0x00,               // 11: lea rax, [rel ud] ; gate 6, #UD: back from ring 3
    0xBF, 0x60, 0xA0, 0x00, 0x00,                           // 18: mov edi, IDT_BASE + 6 * 16
    0xE8, 0x33, 0x01, 0x00, 0x00,                           // 1d: call gate
    0x0F, 0x01, 0x1D, 0x52, 0x01, 0x00, 0x00,               // 22: lidt [rel idtr]
    0xB9, 0x32, 0x00, 0x00, 0x00,                           // 29: mov ecx, ROUNDS ; ring 0: split locks
    0xF0, 0x83, 0x04, 0x25, 0x7E, 0x70, 0x00, 0x00, 0x01,   // 2e: .plain: lock add dword [abs SUM], 1
    0xFF, 0xC9,                                             // 37: dec ecx
    0x75, 0xF3,                                             // 39: jnz .plain
    0x0F, 0x20, 0xC0,                                       // 3b: mov rax, cr0 ; AM and AC: ring 0 checks no alignment
    0x0D, 0x00, 0x00, 0x04, 0x00,                           // 3e: or eax, CR0_AM
    0x0F, 0x22, 0xC0,                                       // 43: mov cr0, rax
    0x9C,                                                   // 46: pushfq
    0x81, 0x0C, 0x24, 0x00, 0x00, 0x04, 0x00,               // 47: or dword [rsp], RFLAGS_AC
    0x9D,                                                   // 4e: popfq
    0xB9, 0x32, 0x00, 0x00, 0x00,                           // 4f: mov ecx, ROUNDS
    0xF0, 0x83, 0x04, 0x25, 0x7E, 0x70, 0x00, 0x00, 0x01,   // 54: .checked: lock add dword [abs SUM], 1
    0xFF, 0xC9,                                             // 5d: dec ecx
    0x75, 0xF3,                                             // 5f: jnz .checked
    0x48, 0xB8, 0xFF, 0xFF, 0x00, 0x00, 0x00,               // 61: mov rax, 0x00CFF3000000FFFF ; ring 3's data, 0x2B
    0xF3, 0xCF, 0x00,
    0x48, 0x89, 0x04, 0x25, 0x28, 0x10, 0x00, 0x00,         // 6b: mov [abs GDT_BASE + 5 * 8], rax
    0x48, 0xB8, 0xFF, 0xFF, 0x00, 0x00, 0x00,               // 73: mov rax, 0x00AFFB000000FFFF ; ring 3's code, 0x33
    0xFB, 0xAF, 0x00,
    0x48, 0x89, 0x04, 0x25, 0x30, 0x10, 0x00, 0x00,         // 7d: mov [abs GDT_BASE + 6 * 8], rax
    0x0F, 0x01, 0x15, 0xF9, 0x00, 0x00, 0x00,               // 85: lgdt [rel gdtr]
    0x48, 0x83, 0x0C, 0x25, 0x00, 0x20, 0x00, 0x00, 0x04,   // 8c: or qword [abs PML4E], PTE_U ; its 2 MiB ring 3's too
    0x48, 0x83, 0x0C, 0x25, 0x00, 0x30, 0x00, 0x00, 0x04,   // 95: or qword [abs PDPTE], PTE_U
    0x48, 0x83, 0x0C, 0x25, 0x00, 0x40, 0x00, 0x00, 0x04,   // 9e: or qword [abs PDE], PTE_U
    0x0F, 0x20, 0xD8,                                       // a7: mov rax, cr3
    0x0F, 0x22, 0xD8,                                       // aa: mov cr3, rax
    0x48, 0xC7, 0x04, 0x25, 0x04, 0x11, 0x00,               // ad: mov qword [abs TSS_RSP0], KERNEL_STACK
    0x00, 0x00, 0xF0, 0x00, 0x00,
    0x6A, 0x2B,                                             // b9: push USER_DATA ; to ring 3, AC set
    0x68, 0x00, 0xE0, 0x00, 0x00,                           // bb: push USER_STACK
    0x68, 0x02, 0x00, 0x04, 0x00,                           // c0: push RFLAGS_AC | 2
    0x6A, 0x33,                                             // c5: push USER_CODE
    0x48, 0x8D, 0x05, 0x03, 0x00, 0x00, 0x00,               // c7: lea rax, [rel user]
    0x50,                                                   // ce: push rax
    0x48, 0xCF,                                             // cf: iretq
    0xF0, 0x83, 0x04, 0x25, 0x7E, 0x70, 0x00, 0x00, 0x01,   // d1: user: lock add dword [abs SUM], 1 ; ring 3, AM and AC: its own #AC
    0x0F, 0x0B,                                             // da: ud2 ; back to ring 0
    0x50,                                                   // dc: ac: push rax
    0x83, 0x3C, 0x25, 0x00, 0x70, 0x00, 0x00, 0x00,         // dd: cmp dword [abs AC_COUNT], 0
    0x75, 0x26,                                             // e5: jne .again
    0x48, 0x8B, 0x44, 0x24, 0x08,                           // e7: mov rax, [rsp + 8] ; the first one's error code,
    0x89, 0x04, 0x25, 0x04, 0x70, 0x00, 0x00,               // ec: mov [abs AC_ERROR], eax
    0x48, 0x8B, 0x44, 0x24, 0x10,                           // f3: mov rax, [rsp + 16] ; where it came from
    0x48, 0x89, 0x04, 0x25, 0x08, 0x70, 0x00, 0x00,         // f8: mov [abs AC_RIP], rax
    0x48, 0x8B, 0x44, 0x24, 0x18,                           // 100: mov rax, [rsp + 24] ; and its CS
    0x48, 0x89, 0x04, 0x25, 0x10, 0x70, 0x00, 0x00,         // 105: mov [abs AC_CS], rax
    0xFF, 0x04, 0x25, 0x00, 0x70, 0x00, 0x00,               // 10d: .again: inc dword [abs AC_COUNT]
    0x83, 0x3C, 0x25, 0x00, 0x70, 0x00, 0x00, 0x10,         // 114: cmp dword [abs AC_COUNT], 16
    0x73, 0x33,                                             // 11c: jae dead ; one after another: not its own
    0x81, 0x64, 0x24, 0x20, 0xFF, 0xFF, 0xFB, 0xFF,         // 11e: and dword [rsp + 32], ~RFLAGS_AC ; AC off: a split lock alone
    0x58,                                                   // 126: pop rax
    0x48, 0x83, 0xC4, 0x08,                                 // 127: add rsp, 8
    0x48, 0xCF,                                             // 12b: iretq
    0x48, 0x8B, 0x04, 0x24,                                 // 12d: ud: mov rax, [rsp]
    0x48, 0x89, 0x04, 0x25, 0x18, 0x70, 0x00, 0x00,         // 131: mov [abs UD_RIP], rax
    0x48, 0x8B, 0x44, 0x24, 0x08,                           // 139: mov rax, [rsp + 8]
    0x48, 0x89, 0x04, 0x25, 0x20, 0x70, 0x00, 0x00,         // 13e: mov [abs UD_CS], rax
    0xC7, 0x04, 0x25, 0x28, 0x70, 0x00, 0x00,               // 146: mov dword [abs DONE], 'SPLK'
    0x53, 0x50, 0x4C, 0x4B,
    0xFA,                                                   // 151: dead: cli
    0xF4,                                                   // 152: .halt: hlt
    0xEB, 0xFD,                                             // 153: jmp .halt
    0x66, 0x89, 0x07,                                       // 155: gate: mov word [rdi], ax
    0x66, 0xC7, 0x47, 0x02, 0x08, 0x00,                     // 158: mov word [rdi + 2], 0x08
    0x66, 0xC7, 0x47, 0x04, 0x00, 0x8E,                     // 15e: mov word [rdi + 4], 0x8E00
    0x48, 0xC1, 0xE8, 0x10,                                 // 164: shr rax, 16
    0x66, 0x89, 0x47, 0x06,                                 // 168: mov word [rdi + 6], ax
    0x48, 0xC1, 0xE8, 0x10,                                 // 16c: shr rax, 16
    0x89, 0x47, 0x08,                                       // 170: mov dword [rdi + 8], eax
    0xC7, 0x47, 0x0C, 0x00, 0x00, 0x00, 0x00,               // 173: mov dword [rdi + 12], 0
    0xC3,                                                   // 17a: ret
    0x1F, 0x01,                                             // 17b: idtr: dw 18 * 16 - 1 ; gates 0 to 17
    0x00, 0xA0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,         // 17d: dq IDT_BASE
    0x37, 0x00,                                             // 185: gdtr: dw 7 * 8 - 1 ; and two entries for ring 3
    0x00, 0x10, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,         // 187: dq GDT_BASE
];

/* What the guest leaves at `RESULTS`: the #ACs its handler took at +0, the
 * first one's error code at +4, RIP at +8 and CS at +0x10; where its #UD came
 * from at +0x18, and CS at +0x20; 'SPLK' at +0x28 once back in ring 0; and its
 * adds' sum at +0x7E, across the line at +0x80. */
const SPLITLOCK_ACS: u64 = RESULTS;
const SPLITLOCK_AC_ERROR: u64 = RESULTS + 0x4;
const SPLITLOCK_AC_RIP: u64 = RESULTS + 0x8;
const SPLITLOCK_AC_CS: u64 = RESULTS + 0x10;
const SPLITLOCK_UD_RIP: u64 = RESULTS + 0x18;
const SPLITLOCK_UD_CS: u64 = RESULTS + 0x20;
const SPLITLOCK_DONE: u64 = RESULTS + 0x28;
const SPLITLOCK_SUM: u64 = RESULTS + 0x7E;
const SPLITLOCK_MARK: u32 = u32::from_le_bytes(*b"SPLK");
/// Its adds: fifty in ring 0, fifty more with AM and AC, one in ring 3.
const SPLITLOCK_ADDS: u32 = 101;
/// Ring 3's add, and the UD2 after it.
const SPLITLOCK_USER_ADD: u64 = ENTRY + 0xD1;
const SPLITLOCK_USER_UD: u64 = ENTRY + 0xDA;
/// Ring 3's code selector, RPL 3.
const SPLITLOCK_USER_CS: u64 = 0x33;

const SPLITLOCK_GUEST: OneCpuGuest =
    OneCpuGuest { name: SPLITLOCK_NAME, about: SPLITLOCK_ABOUT, code: SPLITLOCK_CODE, check: check_split_lock };

/// Every add ran once -- none skipped by a step, none run twice -- and the
/// guest came back from ring 3 by its UD2 and halted. Where this CPU detects
/// split locks all 101 were stepped past, and the one #AC its handler took
/// was ring 3's, from the add; where it does not none was, and that #AC is
/// the CPU's to raise -- an emulator that checks no alignment raises none.
fn check_split_lock(m: &GuestMemory, stopped: &Stopped, counts: &Counts) -> core::result::Result<String, String> {
    let dword = |gpa| m.read_obj::<u32>(gpa).map_err(|e| alloc::format!("its results cannot be read: {}", e));
    let qword = |gpa| m.read_obj::<u64>(gpa).map_err(|e| alloc::format!("its results cannot be read: {}", e));
    let (sum, acs) = (dword(SPLITLOCK_SUM)?, dword(SPLITLOCK_ACS)?);
    let (ac_rip, ac_cs, ac_error) = (qword(SPLITLOCK_AC_RIP)?, qword(SPLITLOCK_AC_CS)?, dword(SPLITLOCK_AC_ERROR)?);
    if acs > 1 {
        return Err(alloc::format!("its #AC handler ran {} times, the first at {:#x} from cs {:#x}: a split lock given \
                                   to the guest as an #AC it never asked for", acs, ac_rip, ac_cs));
    }
    if !matches!(stopped.stop, GuestStop::Halted { .. }) {
        return Err(alloc::format!("it did not run to its halt: its adds summed to {} of {}", sum, SPLITLOCK_ADDS));
    }
    let (done, ud_rip, ud_cs) = (dword(SPLITLOCK_DONE)?, qword(SPLITLOCK_UD_RIP)?, qword(SPLITLOCK_UD_CS)?);
    if done != SPLITLOCK_MARK || ud_rip != SPLITLOCK_USER_UD || ud_cs != SPLITLOCK_USER_CS {
        return Err(alloc::format!("its mark is {:#x}, and its #UD came from {:#x}, cs {:#x}: wanted ring 3's UD2 at \
                                   {:#x}", done, ud_rip, ud_cs, SPLITLOCK_USER_UD));
    }
    if sum != SPLITLOCK_ADDS {
        return Err(alloc::format!("its adds summed to {}, not {}: a split lock skipped, or run twice", sum,
                                  SPLITLOCK_ADDS));
    }
    if acs == 1 && (ac_rip != SPLITLOCK_USER_ADD || ac_cs != SPLITLOCK_USER_CS || ac_error != 0) {
        return Err(alloc::format!("its #AC came from {:#x}, cs {:#x}, error {:#x}: wanted ring 3's add at {:#x}, \
                                   error 0", ac_rip, ac_cs, ac_error, SPLITLOCK_USER_ADD));
    }
    if kcore::cpu::split_lock_detect_here() {
        if acs != 1 || counts.split_locks != u64::from(SPLITLOCK_ADDS) {
            return Err(alloc::format!("this CPU detecting split locks, {} were stepped past and its #AC handler ran \
                                       {} times: wanted all {}, and ring 3's alignment check once",
                                      counts.split_locks, acs, SPLITLOCK_ADDS));
        }
        return Ok(alloc::format!("all {} adds ran once each, every one a split lock stepped past and none given to \
                                  the guest; ring 3's alignment check its own #AC, to its handler", SPLITLOCK_ADDS));
    }
    if counts.split_locks != 0 {
        return Err(alloc::format!("{} split locks stepped past where this CPU detects none", counts.split_locks));
    }
    Ok(alloc::format!("all {} adds ran once each, no split lock detected here; ring 3's alignment check {}",
                      SPLITLOCK_ADDS,
                      if acs == 1 { "its own #AC, to its handler" } else { "not raised: the CPU checks no alignment" }))
}

/* ---- instr: instructions both extensions stop a guest at, answered ---- */

/* The instr guest: one CPU, with an IDT of its own: a #UD handler that
 * keeps where it faulted, counts, and returns past the two-byte RSM, and a
 * #DB handler that keeps DR6 and where it returns to, counts, and clears TF
 * in its frame. It runs RSM -- any CPL's to run, and a #UD outside SMM,
 * where every guest is -- and INVD, which would throw away the host's dirty
 * lines with the guest's; each is an intercept, or under VT-x an exit
 * whatever the controls say, and each was once an exit no arm answered: RSM
 * from a user process stopped its whole VM under AMD-V, and INVD from the
 * guest's kernel under both. Now RSM is the #UD a CPU gives and INVD is
 * stepped past, as KVM steps past it. Then TF, by POPFQ, over a CPUID: an
 * exit the host performs, whose single step's #DB the CPU never raises, and
 * the host has to -- after the CPUID, DR6.BS set; it once raised none, and
 * a debugger's `stepi` over a CPUID landed one instruction late. The output
 * of `nasm -f bin`, `bits 64` and `org 0x8000`. */
const INSTR_NAME: &str = "instr";
const INSTR_ABOUT: &str = "RSM and INVD, which both extensions stop a guest at, and a single step over a CPUID: the \
                           #UD a CPU gives for the first, the second stepped past, and the step's #DB after the third";

const INSTR_CODE: &[u8] = &[
    0x48, 0x8D, 0x05, 0x69, 0x00, 0x00, 0x00,               // start: lea rax, [rel ud] ; gate 6, #UD
    0xBF, 0x60, 0xA0, 0x00, 0x00,                           // mov edi, IDT_BASE + 6 * 16
    0xE8, 0x39, 0x00, 0x00, 0x00,                           // call gate
    0x48, 0x8D, 0x05, 0x76, 0x00, 0x00, 0x00,               // lea rax, [rel db] ; gate 1, #DB
    0xBF, 0x10, 0xA0, 0x00, 0x00,                           // mov edi, IDT_BASE + 1 * 16
    0xE8, 0x28, 0x00, 0x00, 0x00,                           // call gate
    0x0F, 0x01, 0x1D, 0x91, 0x00, 0x00, 0x00,               // lidt [rel idtr]
    0x0F, 0xAA,                                             // 29: rsm_at: rsm ; outside SMM: #UD, at any CPL -- the host's to give
    0x0F, 0x08,                                             // invd ; the host's dirty lines: stepped past, not run
    0x31, 0xC0,                                             // xor eax, eax
    0x9C,                                                   // pushfq
    0x48, 0x81, 0x0C, 0x24, 0x00, 0x01, 0x00, 0x00,         // or qword [rsp], 0x100 ; TF: a trap after the next instruction
    0x9D,                                                   // popfq
    0x0F, 0xA2,                                             // 39: cpuid ; performed by the host: its single step the host's to give
    0xC7, 0x04, 0x25, 0x10, 0x70, 0x00, 0x00,               // 3b: after: mov dword [abs INSTR_DONE], 0x52534E49 ; "INSR"
    0x49, 0x4E, 0x53, 0x52,
    0xFA,                                                   // cli
    0xF4,                                                   // .dead: hlt
    0xEB, 0xFD,                                             // jmp .dead
    0x66, 0x89, 0x07,                                       // gate: mov word [rdi], ax ; an interrupt gate for rax
    0x66, 0xC7, 0x47, 0x02, 0x08, 0x00,                     // mov word [rdi + 2], 0x08
    0x66, 0xC7, 0x47, 0x04, 0x00, 0x8E,                     // mov word [rdi + 4], 0x8E00
    0x48, 0xC1, 0xE8, 0x10,                                 // shr rax, 16
    0x66, 0x89, 0x47, 0x06,                                 // mov word [rdi + 6], ax
    0x48, 0xC1, 0xE8, 0x10,                                 // shr rax, 16
    0x89, 0x47, 0x08,                                       // mov dword [rdi + 8], eax
    0xC7, 0x47, 0x0C, 0x00, 0x00, 0x00, 0x00,               // mov dword [rdi + 12], 0
    0xC3,                                                   // ret
    0x50,                                                   // ud: push rax
    0x48, 0x8B, 0x44, 0x24, 0x08,                           // mov rax, [rsp + 8] ; where it faulted
    0x48, 0x89, 0x04, 0x25, 0x08, 0x70, 0x00, 0x00,         // mov [abs INSTR_AT], rax
    0xFF, 0x04, 0x25, 0x00, 0x70, 0x00, 0x00,               // inc dword [abs INSTR_COUNT]
    0x48, 0x83, 0x44, 0x24, 0x08, 0x02,                     // add qword [rsp + 8], 2 ; past the rsm
    0x58,                                                   // pop rax
    0x48, 0xCF,                                             // iretq
    0x50,                                                   // db: push rax
    0x0F, 0x21, 0xF0,                                       // mov rax, dr6
    0x48, 0x89, 0x04, 0x25, 0x28, 0x70, 0x00, 0x00,         // mov [abs INSTR_DR6], rax
    0x48, 0x8B, 0x44, 0x24, 0x08,                           // mov rax, [rsp + 8] ; where it returns to
    0x48, 0x89, 0x04, 0x25, 0x20, 0x70, 0x00, 0x00,         // mov [abs INSTR_DB_AT], rax
    0xFF, 0x04, 0x25, 0x18, 0x70, 0x00, 0x00,               // inc dword [abs INSTR_DBS]
    0x48, 0x81, 0x64, 0x24, 0x18, 0xFF, 0xFE, 0xFF, 0xFF,   // and qword [rsp + 24], ~0x100 ; TF off in the frame
    0x58,                                                   // pop rax
    0x48, 0xCF,                                             // iretq
    0x6F, 0x00,                                             // idtr: dw 7 * 16 - 1 ; gates 0-6
    0x00, 0xA0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,         // dq IDT_BASE
];

/// What it leaves at `RESULTS`: the #UDs its handler took and where the
/// last was, its mark once at its end, and the #DBs its handler took, where
/// the last returned to and the DR6 it read.
const INSTR_COUNT: u64 = RESULTS;
const INSTR_AT: u64 = RESULTS + 0x8;
const INSTR_DONE: u64 = RESULTS + 0x10;
const INSTR_DBS: u64 = RESULTS + 0x18;
const INSTR_DB_AT: u64 = RESULTS + 0x20;
const INSTR_DR6: u64 = RESULTS + 0x28;
const INSTR_MARK: u32 = u32::from_le_bytes(*b"INSR");
/// Where its RSM is, and where the instruction after its CPUID.
const INSTR_RSM_AT: u64 = ENTRY + 0x29;
const INSTR_AFTER_CPUID: u64 = ENTRY + 0x3B;
const INSTR_DR6_BS: u64 = 1 << 14;

const INSTR_GUEST: OneCpuGuest = OneCpuGuest { name: INSTR_NAME, about: INSTR_ABOUT, code: INSTR_CODE, check: check_instr };

fn check_instr(m: &GuestMemory, stopped: &Stopped, counts: &Counts) -> core::result::Result<String, String> {
    let read = |gpa| m.read_obj::<u64>(gpa).map_err(|e| alloc::format!("its results cannot be read: {}", e));
    let count = read(INSTR_COUNT)? as u32;
    if !matches!(stopped.stop, GuestStop::Halted { .. }) {
        return Err(alloc::format!("it did not run to its halt -- an exit with no answer stops a guest -- its \
                                   handler having run {} times", count));
    }
    let done = read(INSTR_DONE)? as u32;
    let at = read(INSTR_AT)?;
    if done != INSTR_MARK || count != 1 || at != INSTR_RSM_AT {
        return Err(alloc::format!("its #UD handler ran {} times, the last at {:#x}, and its mark is {:#x}: wanted \
                                   once, at the RSM at {:#x}", count, at, done, INSTR_RSM_AT));
    }
    /* AMD-V stops the guest at its RSM and the host gives the #UD; VT-x
     * does not stop it there, and the CPU gives it. INVD stops it on both. */
    if counts.ud > 1 || counts.wbinvd != 1 {
        return Err(alloc::format!("the host gave {} #UDs and stepped past {} WBINVDs and INVDs, not at most 1 and 1",
                                  counts.ud, counts.wbinvd));
    }
    let (dbs, db_at, dr6) = (read(INSTR_DBS)? as u32, read(INSTR_DB_AT)?, read(INSTR_DR6)?);
    if dbs != 1 || db_at != INSTR_AFTER_CPUID || dr6 & INSTR_DR6_BS == 0 {
        return Err(alloc::format!("its #DB handler ran {} times, the last returning to {:#x} with DR6 {:#x}: wanted \
                                   once, after the CPUID it single-stepped at {:#x}, with BS -- the step's #DB the \
                                   host owed it", dbs, db_at, dr6, INSTR_AFTER_CPUID));
    }
    Ok(alloc::format!("its RSM a #UD of its own handler's, at the RSM -- {}; its INVD stepped past; its single step \
                       over a CPUID a #DB after it, DR6.BS set; and it ran on to its halt",
                      if counts.ud == 1 { "the host's to give" } else { "the CPU's own" }))
}

/* ---- dr: a guest's DR0-DR3 its own ---- */

const DR_NAME: &str = "dr";
const DR_ABOUT: &str = "two VMs on one CPU, one after the other: each reads DR0-DR3 as it starts, writes a pattern \
                        of its own into them and reads it back, and sets a breakpoint on an instruction of its own \
                        -- neither reads the other's, and each one's breakpoint fires";

/* A Linux guest's CPU, one, in long mode with an IDT of its own, whose #DB
 * handler counts each, keeps DR6 and where it returns to, and turns the
 * breakpoints off -- an execution breakpoint is a fault, and its
 * instruction would raise it again. It reads DR0-DR3 as it starts; writes a
 * pattern of its own into them -- the host's word at +0x100 and the three
 * after it -- through four registers, and reads it back through a fifth;
 * points DR0 at its breakpoint, the host's word at +0x108 -- one of the two
 * `ret`s, each VM's its own -- arms it in DR7 for execution and calls it --
 * a #DB at the `ret`, before it runs -- then reads DR0 once more, leaves its
 * mark and halts. An execution breakpoint rather than a data one: QEMU
 * 10.2's TCG never gets past a store a data breakpoint watches in a nested
 * guest -- it retries the store for good, takes no interrupt, and the host
 * has lost the CPU -- with these registers the guest's or the CPU's.
 * Assembled from this source with clang, the offsets in the comments its
 * listing's. */
const DR_CODE: &[u8] = &[
    0x48, 0x8D, 0x05, 0xE5, 0x00, 0x00, 0x00,               // 00: start: lea rax, [rip + db] ; gate 1, #DB
    0xBF, 0x10, 0xA0, 0x00, 0x00,                           // 07: mov edi, 0xA010
    0xE8, 0xB5, 0x00, 0x00, 0x00,                           // 0c: call gate
    0x0F, 0x01, 0x1D, 0x0A, 0x01, 0x00, 0x00,               // 11: lidt [rip + idtr]
    0x0F, 0x21, 0xC0,                                       // 18: mov rax, dr0 ; DR0-DR3 as the CPU starts: 0
    0x48, 0x89, 0x04, 0x25, 0x00, 0x70, 0x00, 0x00,         // 1b: mov [0x7000], rax
    0x0F, 0x21, 0xC8,                                       // 23: mov rax, dr1
    0x48, 0x89, 0x04, 0x25, 0x08, 0x70, 0x00, 0x00,         // 26: mov [0x7008], rax
    0x0F, 0x21, 0xD0,                                       // 2e: mov rax, dr2
    0x48, 0x89, 0x04, 0x25, 0x10, 0x70, 0x00, 0x00,         // 31: mov [0x7010], rax
    0x0F, 0x21, 0xD8,                                       // 39: mov rax, dr3
    0x48, 0x89, 0x04, 0x25, 0x18, 0x70, 0x00, 0x00,         // 3c: mov [0x7018], rax
    0x48, 0x8B, 0x1C, 0x25, 0x00, 0x71, 0x00, 0x00,         // 44: mov rbx, [0x7100] ; a pattern of its own into them
    0x0F, 0x23, 0xC3,                                       // 4c: mov dr0, rbx
    0x48, 0x8D, 0x4B, 0x01,                                 // 4f: lea rcx, [rbx + 1]
    0x0F, 0x23, 0xC9,                                       // 53: mov dr1, rcx
    0x48, 0x8D, 0x53, 0x02,                                 // 56: lea rdx, [rbx + 2]
    0x0F, 0x23, 0xD2,                                       // 5a: mov dr2, rdx
    0x4C, 0x8D, 0x4B, 0x03,                                 // 5d: lea r9, [rbx + 3]
    0x41, 0x0F, 0x23, 0xD9,                                 // 61: mov dr3, r9
    0x41, 0x0F, 0x21, 0xC2,                                 // 65: mov r10, dr0 ; and back, through R10
    0x4C, 0x89, 0x14, 0x25, 0x20, 0x70, 0x00, 0x00,         // 69: mov [0x7020], r10
    0x41, 0x0F, 0x21, 0xCA,                                 // 71: mov r10, dr1
    0x4C, 0x89, 0x14, 0x25, 0x28, 0x70, 0x00, 0x00,         // 75: mov [0x7028], r10
    0x41, 0x0F, 0x21, 0xD2,                                 // 7d: mov r10, dr2
    0x4C, 0x89, 0x14, 0x25, 0x30, 0x70, 0x00, 0x00,         // 81: mov [0x7030], r10
    0x41, 0x0F, 0x21, 0xDA,                                 // 89: mov r10, dr3
    0x4C, 0x89, 0x14, 0x25, 0x38, 0x70, 0x00, 0x00,         // 8d: mov [0x7038], r10
    0x48, 0x8B, 0x3C, 0x25, 0x08, 0x71, 0x00, 0x00,         // 95: mov rdi, [0x7108] ; its breakpoint: one of the two rets
    0x0F, 0x23, 0xC7,                                       // 9d: mov dr0, rdi
    0xB8, 0x01, 0x04, 0x00, 0x00,                           // a0: mov eax, 0x401 ; DR7: L0, on execution
    0x0F, 0x23, 0xF8,                                       // a5: mov dr7, rax
    0xFF, 0xD7,                                             // a8: call rdi ; a #DB at the ret, before it runs
    0x0F, 0x21, 0xC0,                                       // aa: mov rax, dr0
    0x48, 0x89, 0x04, 0x25, 0x58, 0x70, 0x00, 0x00,         // ad: mov [0x7058], rax
    0xC7, 0x04, 0x25, 0x60, 0x70, 0x00, 0x00,               // b5: mov dword [0x7060], 'DREG'
    0x44, 0x52, 0x45, 0x47,
    0xFA,                                                   // c0: cli
    0xF4,                                                   // c1: dead: hlt
    0xEB, 0xFD,                                             // c2: jmp dead
    0xC3,                                                   // c4: ret_a: ret ; vm A's breakpoint
    0xC3,                                                   // c5: ret_b: ret ; vm B's
    0x66, 0x89, 0x07,                                       // c6: gate: mov word [rdi], ax
    0x66, 0xC7, 0x47, 0x02, 0x08, 0x00,                     // c9: mov word [rdi + 2], 0x08
    0x66, 0xC7, 0x47, 0x04, 0x00, 0x8E,                     // cf: mov word [rdi + 4], 0x8E00
    0x48, 0xC1, 0xE8, 0x10,                                 // d5: shr rax, 16
    0x66, 0x89, 0x47, 0x06,                                 // d9: mov word [rdi + 6], ax
    0x48, 0xC1, 0xE8, 0x10,                                 // dd: shr rax, 16
    0x89, 0x47, 0x08,                                       // e1: mov dword [rdi + 8], eax
    0xC7, 0x47, 0x0C, 0x00, 0x00, 0x00, 0x00,               // e4: mov dword [rdi + 12], 0
    0xC3,                                                   // eb: ret
    0x50,                                                   // ec: db: push rax
    0x53,                                                   // ed: push rbx
    0x48, 0xFF, 0x04, 0x25, 0x40, 0x70, 0x00, 0x00,         // ee: inc qword [0x7040] ; how many
    0x0F, 0x21, 0xF3,                                       // f6: mov rbx, dr6
    0x48, 0x89, 0x1C, 0x25, 0x48, 0x70, 0x00, 0x00,         // f9: mov [0x7048], rbx
    0x48, 0x8B, 0x5C, 0x24, 0x10,                           // 101: mov rbx, [rsp + 16] ; where it returns to: the ret
    0x48, 0x89, 0x1C, 0x25, 0x50, 0x70, 0x00, 0x00,         // 106: mov [0x7050], rbx
    0xBB, 0xF0, 0x0F, 0xFF, 0xFF,                           // 10e: mov ebx, 0xFFFF0FF0
    0x0F, 0x23, 0xF3,                                       // 113: mov dr6, rbx ; for the next
    0xBB, 0x00, 0x04, 0x00, 0x00,                           // 116: mov ebx, 0x400
    0x0F, 0x23, 0xFB,                                       // 11b: mov dr7, rbx ; off, or the ret faults again
    0x5B,                                                   // 11e: pop rbx
    0x58,                                                   // 11f: pop rax
    0x48, 0xCF,                                             // 120: iretq
    0x1F, 0x00,                                             // 122: idtr: dw 0x1F ; two gates
    0x00, 0xA0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,         // dq 0xA000
];

/* What the guest leaves at `RESULTS`: DR0-DR3 as it started at +0, as it
 * read them back at +0x20, the #DBs its handler took at +0x40, the DR6 and
 * where the last returned to at +0x48 and +0x50, DR0 at the end at +0x58,
 * and 'DREG' at +0x60 once done; and what the host gives it, at +0x100 and
 * +0x108. */
const DR_FIRST: u64 = RESULTS;
const DR_BACK: u64 = RESULTS + 0x20;
const DR_COUNT: u64 = RESULTS + 0x40;
const DR_DR6: u64 = RESULTS + 0x48;
const DR_RETURN: u64 = RESULTS + 0x50;
const DR_LAST: u64 = RESULTS + 0x58;
const DR_DONE: u64 = RESULTS + 0x60;
const DR_MARK: u32 = u32::from_le_bytes(*b"DREG");
const DR_PATTERN: u64 = RESULTS + 0x100;
const DR_BREAK: u64 = RESULTS + 0x108;
/// The two `ret`s, one each VM's breakpoint: in a place of its own, so that
/// a breakpoint left at the other's would not fire.
const DR_RET_A: u64 = ENTRY + 0xC4;
const DR_RET_B: u64 = ENTRY + 0xC5;
/// DR6's bit for a breakpoint of DR0's.
const DR6_B0: u64 = 1 << 0;
/// The `mov`s of DR0-DR3 each VM makes: four reads, four writes, the four
/// read back, DR0 pointed at its breakpoint and read at the end.
const DR_MOVES: u64 = 14;
/// Every `mov` of a debug register each VM makes, which VT-x stops a guest
/// at: those, DR7 armed, and in its #DB handler DR6 read and cleared and
/// DR7 turned off.
const DR_MOVES_ALL: u64 = 18;
/// The two VMs: the first word of each one's pattern -- a kernel's
/// address, nothing a CPU out of reset holds -- and its breakpoint.
const DR_VMS: [(u64, u64); 2] = [(0xFFFF_FFFF_8100_0000, DR_RET_A), (0xFFFF_FFFF_8200_0000, DR_RET_B)];
const DR_BUDGET_MS: u64 = 10_000;

/// What one VM of the dr guest did: where it ran, what the run loop
/// counted, how it stopped, and what it left.
struct DrRun {
    cpu: Option<u32>,
    us: u64,
    counts: Counts,
    stopped: Stopped,
    /// Its VMCB asked the CPU to stop it at every read and write of
    /// DR0-DR3, or its VMCS at every `mov` of a debug register.
    asked: bool,
    first: [u64; 4],
    back: [u64; 4],
    count: u64,
    dr6: u64,
    returned: u64,
    last: u64,
    done: u32,
}

/// Run one VM of the dr guest, with `pattern` and the breakpoint `at` its
/// own, on the CPU this runs on.
fn run_dr_vm(machine: &Arc<Machine>, pattern: u64, at: u64) -> core::result::Result<DrRun, String> {
    let made = |e: hvarch::Error| alloc::format!("could not be made: {}", e);
    let Some(doorbells) = Doorbells::new(1) else { return Err(String::from("out of memory")) };
    let (guest, mut cpus) = LinuxGuest::new(machine, MEMORY, false, 1, Arc::new(doorbells), false, false).map_err(made)?;
    let Some(bsp) = cpus.first_mut() else { return Err(String::from("no CPU")) };
    let m = guest.memory();
    one_cpu_board(m, &mut *bsp, DR_CODE)
        .and_then(|_| m.write_obj(DR_PATTERN, &pattern))
        .and_then(|_| m.write_obj(DR_BREAK, &at))
        .map_err(made)?;
    let start = time::boot_time_ns();
    let deadline = start.saturating_add(DR_BUDGET_MS * kcore::consts::NS_PER_MS);
    let counts = guest.run(&mut *bsp, machine, deadline, &Quiet);
    use hvarch::x86::svm::vmcb::intercept::dr::{READ_DR0_3, WRITE_DR0_3};
    let asked = match &*bsp.backend_mut() {
        Backend::Svm(v) => v.control().intercept_dr & (READ_DR0_3 | WRITE_DR0_3) == READ_DR0_3 | WRITE_DR0_3,
        Backend::Vmx(v) => v.stops_debug_movs(),
    };
    drop(cpus);
    let us = time::boot_time_ns().saturating_sub(start) / kcore::consts::NS_PER_US;
    let stopped = guest.take_stopped()
        .unwrap_or(Stopped { stop: GuestStop::Requested, cpu: 0, dump: String::new() });
    let cpu = guest.cpu_states().first().and_then(|&(_, h)| h);
    let unread = |e: hvarch::Error| alloc::format!("its results cannot be read: {}", e);
    let qword = |at: u64| m.read_obj::<u64>(at).map_err(unread);
    let four = |at: u64| -> core::result::Result<[u64; 4], String> {
        Ok([qword(at)?, qword(at + 8)?, qword(at + 16)?, qword(at + 24)?])
    };
    Ok(DrRun {
        cpu,
        us,
        counts,
        stopped,
        asked,
        first: four(DR_FIRST)?,
        back: four(DR_BACK)?,
        count: qword(DR_COUNT)?,
        dr6: qword(DR_DR6)?,
        returned: qword(DR_RETURN)?,
        last: qword(DR_LAST)?,
        done: m.read_obj::<u32>(DR_DONE).map_err(unread)?,
    })
}

/// Run the dr guest: two VMs of one CPU each, one after the other on the
/// CPU this runs on, through the run loop a Linux guest's go through.
#[inline(never)]
fn run_dr(machine: &Arc<Machine>, out: &mut dyn Write) -> bool {
    let _ = writeln!(out, "hv: guest {} -- {}", DR_NAME, DR_ABOUT);
    let vmx = matches!(machine.ext(), Ok(hvarch::Ext::Vmx));
    let mut runs = alloc::vec::Vec::new();
    for &(pattern, at) in DR_VMS.iter() {
        match run_dr_vm(machine, pattern, at) {
            Ok(run) => {
                if let GuestStop::Refused(Refusal::NotOn(cpu)) = run.stopped.stop {
                    let _ = writeln!(out, "hv: guest {} not run -- the extension is not on for cpu {}: hv on first",
                                     DR_NAME, cpu);
                    return false;
                }
                runs.push(run);
            }
            Err(why) => {
                let _ = writeln!(out, "hv: guest {} FAILED -- {}", DR_NAME, why);
                return false;
            }
        }
    }
    let [a, b] = runs.as_slice() else {
        let _ = writeln!(out, "hv: guest {} FAILED -- {} VMs run, not two", DR_NAME, runs.len());
        return false;
    };
    let on = |c: Option<u32>| c.map_or(String::from("no cpu"), |c| alloc::format!("cpu {}", c));
    let _ = writeln!(out, "  ran on     {}, {} us -- vm A; vm B on {}, {} us", on(a.cpu), a.us, on(b.cpu), b.us);
    let _ = writeln!(out, "  exits      {} and {}, {} and {} movs of debug registers performed, {} and {} exceptions \
                           given back",
                     a.counts.exits, b.counts.exits, a.counts.dr, b.counts.dr, a.counts.reflected,
                     b.counts.reflected);
    let (mut says_a, mut says_b) = (String::new(), String::new());
    let _ = describe_stop(&a.stopped.stop, 1, DR_BUDGET_MS, &mut says_a);
    let _ = describe_stop(&b.stopped.stop, 1, DR_BUDGET_MS, &mut says_b);
    let _ = writeln!(out, "  stopped    vm A {}; vm B {}", says_a, says_b);

    match check_dr(a, b, vmx) {
        Ok(checked) => {
            let _ = writeln!(out, "  checked    {}", checked);
            let _ = writeln!(out, "hv: guest {} ok", DR_NAME);
            true
        }
        Err(why) => {
            let _ = writeln!(out, "hv: guest {} FAILED -- {}", DR_NAME, why);
            for (name, run) in [("A", a), ("B", b)] {
                let _ = writeln!(out, "  vm {}'s cpu {} as it stopped:", name, run.stopped.cpu);
                let _ = out.write_str(&run.stopped.dump);
            }
            false
        }
    }
}

/// Both VMs ran on one CPU -- where the first's addresses would be the
/// second's to read, were the CPU's DR0-DR3 the guests' -- each to its halt;
/// each read 0 in all four as it started, the second where the first had
/// left its own; each read back the pattern it wrote; each one's
/// breakpoint, at an address of its own, fired once -- DR6.B0, at its `ret`
/// -- which only DR0 made its own before its entry can do; and each VMCB
/// asked to stop every `mov` of DR0-DR3, every one performed by the host --
/// under VT-x each VMCS every `mov` of a debug register, DR6 and DR7's too.
fn check_dr(a: &DrRun, b: &DrRun, vmx: bool) -> core::result::Result<String, String> {
    let moves = if vmx { DR_MOVES_ALL } else { DR_MOVES };
    if a.cpu.is_none() || a.cpu != b.cpu {
        return Err(alloc::format!("the VMs ran on {:?} and {:?}: not one CPU, where the first's registers would be \
                                   the second's", a.cpu, b.cpu));
    }
    /* Each property for both VMs before the next: what each was to see --
     * 0 where the other had left its own -- before how the host made it so,
     * so that a world switch which does not keep them apart is told by that
     * and not by its mechanism. */
    let runs = [("A", a, DR_VMS[0]), ("B", b, DR_VMS[1])];
    for (name, run, _) in runs {
        if !matches!(run.stopped.stop, GuestStop::Halted { .. }) || run.done != DR_MARK {
            return Err(alloc::format!("vm {} did not run to its halt: its mark is {:#x}", name, run.done));
        }
    }
    for (name, run, _) in runs {
        if run.first != [0; 4] {
            return Err(alloc::format!("vm {} read DR0-DR3 {} as it started, not 0", name, dr_four(&run.first)));
        }
    }
    for (name, run, (pattern, _)) in runs {
        let want = [pattern, pattern + 1, pattern + 2, pattern + 3];
        if run.back != want {
            return Err(alloc::format!("vm {} read back {}, not the {} it wrote", name, dr_four(&run.back),
                                      dr_four(&want)));
        }
    }
    for (name, run, (_, at)) in runs {
        if run.count != 1 || run.dr6 & DR6_B0 == 0 || run.returned != at || run.last != at
            || run.counts.reflected != 1
        {
            return Err(alloc::format!("vm {}'s breakpoint at {:#x}: its handler ran {} times ({} given back), read \
                                       DR6 {:#x} and returned to {:#x}, and DR0 was {:#x} at the end: wanted once, \
                                       B0, and the breakpoint's address both", name, at, run.count,
                                      run.counts.reflected, run.dr6, run.returned, run.last));
        }
    }
    for (name, run, _) in runs {
        if !run.asked || run.counts.dr != moves || run.counts.dr_refused != 0 {
            return Err(alloc::format!("vm {}'s {} asked to stop its movs of debug registers: {}; {} performed and {} \
                                       not made, where it made {}", name, if vmx { "VMCS" } else { "VMCB" }, run.asked,
                                      run.counts.dr, run.counts.dr_refused, moves));
        }
    }
    Ok(alloc::format!("vm B read DR0-DR3 as 0 where vm A had left its own, each read back the pattern it wrote -- \
                       {} movs of debug registers each, performed by the host -- and each one's breakpoint fired at \
                       its own address: DR6.B0, at its ret", moves))
}

/// Four registers' values, on one line.
fn dr_four(r: &[u64; 4]) -> String {
    alloc::format!("{:#x} {:#x} {:#x} {:#x}", r[0], r[1], r[2], r[3])
}

/* ---- avx: a guest's x87, SSE and AVX registers its own, XCR0 too ---- */

const AVX_NAME: &str = "avx";
const AVX_ABOUT: &str = "two CPUs taking turns on one host CPU, by IPI, a SIMD section of the host's -- ChaCha20-Poly1305 \
                         in the kernel's vector registers -- before every entry: each turns on CR4.OSXSAVE and AVX in \
                         XCR0 -- its XSETBVs refused where a CPU refuses them -- reads the XSAVE leaves of its CPUID, \
                         finds YMM0-15 its own as it starts, and at every one of 64 turns finds its YMM registers, \
                         MXCSR and x87 control word as it left them";

/// What each of the avx guest's host sections seals: past the 128 bytes
/// from which the AVX2 code is taken where the CPU has AVX2.
const AVX_SECTION_BYTES: usize = 1024;

/// The avx guest's host: before each entry of either CPU -- the run loop
/// asks it whether to stop then, on the CPU's own task, the guest's
/// registers saved and not yet put back -- ChaCha20-Poly1305 over a buffer
/// by the crypto crate, in a SIMD section of the kernel's on the host CPU
/// both run on. A section marks that CPU's registers nobody's, so the entry
/// after it puts the guest's back: one that went on with what the section
/// left -- zeros, as it closes -- would be a turn whose check the guest
/// fails.
struct Sections {
    key: crypto::ChaCha20Poly1305,
    sealed: core::sync::atomic::AtomicU64,
}

impl Host for Sections {
    fn output(&self, _byte: u8) {}
    fn input(&self, _at_prompt: bool) -> Option<u8> {
        None
    }
    fn stop_requested(&self) -> bool {
        let mut data = [0u8; AVX_SECTION_BYTES];
        let tag = self.key.seal_in_place(&[0; crypto::NONCE_LEN], &[], &mut data);
        let turn = self.sealed.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
        // Once both CPUs carry live patterns, put a preemptible worker
        // between a section and the next guest entry on this very CPU.
        let profile = kcore::simd::Profile::Avx2;
        if turn == 64 && profile.area_size(kcore::cpu::id()) != 0 {
            let here = CpuSet::one(kcore::cpu::id() as usize);
            let worker = kcore::task::spawn_with_simd("hv/avx/worker", profile, here, tag, |unit, want| {
                let key = crypto::ChaCha20Poly1305::new(&[0x5A; crypto::KEY_LEN]);
                let mut bytes = [0; AVX_SECTION_BYTES];
                if kcore::simd::Section::begin().is_none()
                    && key.seal_in_place(&[0; crypto::NONCE_LEN], &[], &mut bytes) == want
                    && unit.dot(&[2; 16], &[-3; 16]) == -96 {
                    kcore::task::set_exit_code(1);
                }
            });
            return worker.map(|task| task.join()) != Ok(1);
        }
        false
    }
}

/* A Linux guest's machine of two CPUs (`smp_board`), both of whose tasks
 * run on the one host CPU the guest is run on -- so that each entry of one
 * finds the other's registers in the CPU, and has its own put back. The
 * first gives itself an IDT -- #UD, #GP and the other CPU's IPI -- and each
 * CPU, the first and then the second, once the first has started it by
 * INIT and start-up IPIs (`AVX_AP_CODE` climbs to long mode as the smp
 * guest's does, and joins the first's code at its second way in): turns
 * its local APIC on -- the second's comes out of INIT software-disabled,
 * and would drop the first's IPIs -- reads leaf 1's ECX, runs an XSETBV
 * with CR4.OSXSAVE clear -- a #UD -- sets OSFXSR, OSXMMEXCPT and OSXSAVE,
 * reads leaf 1's ECX and XCR0 again and leaf 0xD, runs five XSETBVs a CPU
 * refuses -- no x87, AVX without SSE, AVX-512, bit 32, XCR1: a #GP each, its
 * handler counting and stepping past -- and its own, of the x87, SSE and
 * AVX; then reads XCR0, leaf 0xD's first three subleaves and leaf 7, stores
 * YMM0-15 as it started, and loads its own x87 control word, MXCSR and a
 * pattern of its own into YMM0-15. Then 64 turns each, a turn the other's
 * IPI: all of YMM0-15, MXCSR and the control word checked against what it
 * left -- a turn that finds otherwise counted -- its pattern one more in
 * every word and loaded, and the other's turn sent. Each ends with its mark
 * and halts. Assembled from this source with clang, the offsets in the
 * comments its listing's. */
const AVX_CODE: &[u8] = &[
    0xEB, 0x15,                                             // 00: start: jmp bsp ; the first CPU's way in
    0x41, 0xBD, 0x00, 0x78, 0x00, 0x00,                     // 02: ap: mov r13d, 0x7800 ; the second's: its results
    0x45, 0x31, 0xF6,                                       // 08: xor r14d, r14d ; its peer: APIC ID 0
    0xE8, 0x9C, 0x00, 0x00, 0x00,                           // 0b: call setup
    0xE8, 0x2E, 0x03, 0x00, 0x00,                           // 10: call send ; up: the first CPU's turn
    0xEB, 0x65,                                             // 15: jmp rounds
    0x48, 0x8D, 0x05, 0x48, 0x03, 0x00, 0x00,               // 17: bsp: lea rax, [rip + ud] ; gate 6, #UD
    0xBF, 0x60, 0x60, 0x00, 0x00,                           // 1e: mov edi, 0x6060
    0xE8, 0x73, 0x03, 0x00, 0x00,                           // 23: call gate
    0x48, 0x8D, 0x05, 0x42, 0x03, 0x00, 0x00,               // 28: lea rax, [rip + gp] ; gate 13, #GP
    0xBF, 0xD0, 0x60, 0x00, 0x00,                           // 2f: mov edi, 0x60D0
    0xE8, 0x62, 0x03, 0x00, 0x00,                           // 34: call gate
    0x48, 0x8D, 0x05, 0x40, 0x03, 0x00, 0x00,               // 39: lea rax, [rip + ipi] ; gate 0x40, its peer's IPI
    0xBF, 0x00, 0x64, 0x00, 0x00,                           // 40: mov edi, 0x6400
    0xE8, 0x51, 0x03, 0x00, 0x00,                           // 45: call gate
    0x41, 0xBD, 0x00, 0x70, 0x00, 0x00,                     // 4a: mov r13d, 0x7000 ; its results
    0x41, 0xBE, 0x01, 0x00, 0x00, 0x00,                     // 50: mov r14d, 1 ; its peer: APIC ID 1
    0xE8, 0x51, 0x00, 0x00, 0x00,                           // 56: call setup
    0xB9, 0x30, 0x08, 0x00, 0x00,                           // 5b: mov ecx, 0x830 ; ICR, to APIC ID 1
    0xBA, 0x01, 0x00, 0x00, 0x00,                           // 60: mov edx, 1
    0xB8, 0x00, 0x45, 0x00, 0x00,                           // 65: mov eax, 0x4500 ; INIT, asserted
    0x0F, 0x30,                                             // 6a: wrmsr
    0xB8, 0x00, 0x85, 0x00, 0x00,                           // 6c: mov eax, 0x8500 ; INIT, de-asserted
    0x0F, 0x30,                                             // 71: wrmsr
    0xB8, 0x09, 0x06, 0x00, 0x00,                           // 73: mov eax, 0x0609 ; start-up at 0x9000
    0x0F, 0x30,                                             // 78: wrmsr
    0x0F, 0x30,                                             // 7a: wrmsr ; and again, as the MP protocol has it
    0x45, 0x31, 0xFF,                                       // 7c: rounds: xor r15d, r15d ; a turn: from its peer's IPI
    0xE8, 0xCF, 0x02, 0x00, 0x00,                           // 7f: .round: call wait
    0xE8, 0x64, 0x01, 0x00, 0x00,                           // 84: call verify
    0xE8, 0xBA, 0x01, 0x00, 0x00,                           // 89: call bump
    0xE8, 0xB0, 0x02, 0x00, 0x00,                           // 8e: call send
    0x41, 0xFF, 0xC7,                                       // 93: inc r15d
    0x45, 0x89, 0x7D, 0x70,                                 // 96: mov dword [r13 + 0x70], r15d
    0x41, 0x83, 0xFF, 0x40,                                 // 9a: cmp r15d, 64
    0x72, 0xDF,                                             // 9e: jb .Lround
    0x41, 0xC7, 0x45, 0x7C, 0x41, 0x56, 0x58, 0x21,         // a0: mov dword [r13 + 0x7C], 0x21585641 ; 'AVX!'
    0xFA,                                                   // a8: cli
    0xF4,                                                   // a9: .dead: hlt
    0xEB, 0xFD,                                             // aa: jmp .Ldead
    0x0F, 0x01, 0x1D, 0x0E, 0x03, 0x00, 0x00,               // ac: setup: lidt [rip + idtr]
    0xB9, 0x0F, 0x08, 0x00, 0x00,                           // b3: mov ecx, 0x80F ; SVR: its APIC on, or IPIs drop
    0xB8, 0xFF, 0x01, 0x00, 0x00,                           // b8: mov eax, 0x1FF
    0x31, 0xD2,                                             // bd: xor edx, edx
    0x0F, 0x30,                                             // bf: wrmsr
    0xB8, 0x01, 0x00, 0x00, 0x00,                           // c1: mov eax, 1
    0x0F, 0xA2,                                             // c6: cpuid
    0x41, 0x89, 0x4D, 0x00,                                 // c8: mov dword [r13 + 0x00], ecx ; leaf 1 ECX
    0x31, 0xC9,                                             // cc: xor ecx, ecx
    0x31, 0xD2,                                             // ce: xor edx, edx
    0xB8, 0x07, 0x00, 0x00, 0x00,                           // d0: mov eax, 7
    0x0F, 0x01, 0xD1,                                       // d5: xsetbv ; CR4.OSXSAVE clear: a #UD
    0x0F, 0x20, 0xE0,                                       // d8: mov rax, cr4
    0x48, 0x0D, 0x00, 0x06, 0x04, 0x00,                     // db: or rax, 0x40600 ; OSFXSR, OSXMMEXCPT and OSXSAVE
    0x0F, 0x22, 0xE0,                                       // e1: mov cr4, rax
    0xB8, 0x01, 0x00, 0x00, 0x00,                           // e4: mov eax, 1
    0x0F, 0xA2,                                             // e9: cpuid
    0x41, 0x89, 0x4D, 0x04,                                 // eb: mov dword [r13 + 0x04], ecx ; leaf 1 ECX
    0x31, 0xC9,                                             // ef: xor ecx, ecx
    0x0F, 0x01, 0xD0,                                       // f1: xgetbv
    0x41, 0x89, 0x45, 0x10,                                 // f4: mov dword [r13 + 0x10], eax ; XCR0 as it starts
    0x41, 0x89, 0x55, 0x14,                                 // f8: mov dword [r13 + 0x14], edx
    0xB8, 0x0D, 0x00, 0x00, 0x00,                           // fc: mov eax, 0xD
    0x31, 0xC9,                                             // 101: xor ecx, ecx
    0x0F, 0xA2,                                             // 103: cpuid
    0x41, 0x89, 0x45, 0x28,                                 // 105: mov dword [r13 + 0x28], eax ; leaf 0xD
    0x41, 0x89, 0x5D, 0x2C,                                 // 109: mov dword [r13 + 0x2C], ebx
    0x41, 0x89, 0x4D, 0x30,                                 // 10d: mov dword [r13 + 0x30], ecx
    0x41, 0x89, 0x55, 0x34,                                 // 111: mov dword [r13 + 0x34], edx
    0x31, 0xC9,                                             // 115: xor ecx, ecx ; five a CPU refuses, each a #GP:
    0x31, 0xD2,                                             // 117: xor edx, edx
    0x31, 0xC0,                                             // 119: xor eax, eax ; no x87
    0x0F, 0x01, 0xD1,                                       // 11b: xsetbv
    0xB8, 0x05, 0x00, 0x00, 0x00,                           // 11e: mov eax, 5 ; AVX without SSE
    0x0F, 0x01, 0xD1,                                       // 123: xsetbv
    0xB8, 0xE7, 0x00, 0x00, 0x00,                           // 126: mov eax, 0xE7 ; AVX-512, not offered
    0x0F, 0x01, 0xD1,                                       // 12b: xsetbv
    0xB8, 0x07, 0x00, 0x00, 0x00,                           // 12e: mov eax, 7
    0xBA, 0x01, 0x00, 0x00, 0x00,                           // 133: mov edx, 1 ; bit 32
    0x0F, 0x01, 0xD1,                                       // 138: xsetbv
    0x31, 0xD2,                                             // 13b: xor edx, edx
    0xB9, 0x01, 0x00, 0x00, 0x00,                           // 13d: mov ecx, 1 ; XCR1
    0x0F, 0x01, 0xD1,                                       // 142: xsetbv
    0x31, 0xC9,                                             // 145: xor ecx, ecx
    0x0F, 0x01, 0xD0,                                       // 147: xgetbv
    0x41, 0x89, 0x45, 0x18,                                 // 14a: mov dword [r13 + 0x18], eax ; XCR0 after them
    0x41, 0x89, 0x55, 0x1C,                                 // 14e: mov dword [r13 + 0x1C], edx
    0xB8, 0x07, 0x00, 0x00, 0x00,                           // 152: mov eax, 7 ; x87, SSE and AVX
    0x31, 0xD2,                                             // 157: xor edx, edx
    0x0F, 0x01, 0xD1,                                       // 159: xsetbv
    0x0F, 0x01, 0xD0,                                       // 15c: xgetbv
    0x41, 0x89, 0x45, 0x20,                                 // 15f: mov dword [r13 + 0x20], eax ; XCR0 now
    0x41, 0x89, 0x55, 0x24,                                 // 163: mov dword [r13 + 0x24], edx
    0xB8, 0x0D, 0x00, 0x00, 0x00,                           // 167: mov eax, 0xD
    0x31, 0xC9,                                             // 16c: xor ecx, ecx
    0x0F, 0xA2,                                             // 16e: cpuid
    0x41, 0x89, 0x45, 0x38,                                 // 170: mov dword [r13 + 0x38], eax ; leaf 0xD
    0x41, 0x89, 0x5D, 0x3C,                                 // 174: mov dword [r13 + 0x3C], ebx
    0x41, 0x89, 0x4D, 0x40,                                 // 178: mov dword [r13 + 0x40], ecx
    0x41, 0x89, 0x55, 0x44,                                 // 17c: mov dword [r13 + 0x44], edx
    0xB8, 0x0D, 0x00, 0x00, 0x00,                           // 180: mov eax, 0xD
    0xB9, 0x01, 0x00, 0x00, 0x00,                           // 185: mov ecx, 1
    0x0F, 0xA2,                                             // 18a: cpuid
    0x41, 0x89, 0x45, 0x48,                                 // 18c: mov dword [r13 + 0x48], eax ; subleaf 1
    0x41, 0x89, 0x5D, 0x4C,                                 // 190: mov dword [r13 + 0x4C], ebx
    0x41, 0x89, 0x4D, 0x50,                                 // 194: mov dword [r13 + 0x50], ecx
    0x41, 0x89, 0x55, 0x54,                                 // 198: mov dword [r13 + 0x54], edx
    0xB8, 0x0D, 0x00, 0x00, 0x00,                           // 19c: mov eax, 0xD
    0xB9, 0x02, 0x00, 0x00, 0x00,                           // 1a1: mov ecx, 2
    0x0F, 0xA2,                                             // 1a6: cpuid
    0x41, 0x89, 0x45, 0x58,                                 // 1a8: mov dword [r13 + 0x58], eax ; subleaf 2, AVX's
    0x41, 0x89, 0x5D, 0x5C,                                 // 1ac: mov dword [r13 + 0x5C], ebx
    0x41, 0x89, 0x4D, 0x60,                                 // 1b0: mov dword [r13 + 0x60], ecx
    0x41, 0x89, 0x55, 0x64,                                 // 1b4: mov dword [r13 + 0x64], edx
    0xB8, 0x07, 0x00, 0x00, 0x00,                           // 1b8: mov eax, 7
    0x31, 0xC9,                                             // 1bd: xor ecx, ecx
    0x0F, 0xA2,                                             // 1bf: cpuid
    0x41, 0x89, 0x5D, 0x68,                                 // 1c1: mov dword [r13 + 0x68], ebx ; leaf 7
    0x41, 0x89, 0x4D, 0x6C,                                 // 1c5: mov dword [r13 + 0x6C], ecx
    0x49, 0x8D, 0xBD, 0x00, 0x01, 0x00, 0x00,               // 1c9: lea rdi, [r13 + 0x100] ; YMM0-15 as it starts
    0xE8, 0xFA, 0x00, 0x00, 0x00,                           // 1d0: call store
    0x41, 0xD9, 0xAD, 0x8C, 0x00, 0x00, 0x00,               // 1d5: fldcw word [r13 + 0x8C] ; its own FCW and MXCSR
    0x41, 0x0F, 0xAE, 0x95, 0x88, 0x00, 0x00, 0x00,         // 1dc: ldmxcsr dword [r13 + 0x88]
    0x49, 0x8D, 0xB5, 0x00, 0x05, 0x00, 0x00,               // 1e4: lea rsi, [r13 + 0x500] ; and its pattern
    0xEB, 0x6E,                                             // 1eb: jmp load
    0x49, 0x8D, 0xBD, 0x00, 0x03, 0x00, 0x00,               // 1ed: verify: lea rdi, [r13 + 0x300] ; all as it left them?
    0xE8, 0xD6, 0x00, 0x00, 0x00,                           // 1f4: call store
    0x49, 0x8D, 0xB5, 0x00, 0x05, 0x00, 0x00,               // 1f9: lea rsi, [r13 + 0x500]
    0x49, 0x8D, 0xBD, 0x00, 0x03, 0x00, 0x00,               // 200: lea rdi, [r13 + 0x300]
    0xB9, 0x40, 0x00, 0x00, 0x00,                           // 207: mov ecx, 64
    0xF3, 0x48, 0xA7,                                       // 20c: repe cmpsq
    0x75, 0x32,                                             // 20f: jne .Lbad
    0x41, 0x0F, 0xAE, 0x9D, 0x80, 0x00, 0x00, 0x00,         // 211: stmxcsr dword [r13 + 0x80]
    0x41, 0x8B, 0x85, 0x80, 0x00, 0x00, 0x00,               // 219: mov eax, dword [r13 + 0x80]
    0x41, 0x3B, 0x85, 0x88, 0x00, 0x00, 0x00,               // 220: cmp eax, dword [r13 + 0x88]
    0x75, 0x1A,                                             // 227: jne .Lbad
    0x41, 0xD9, 0xBD, 0x84, 0x00, 0x00, 0x00,               // 229: fnstcw word [r13 + 0x84]
    0x66, 0x41, 0x8B, 0x85, 0x84, 0x00, 0x00, 0x00,         // 230: mov ax, word [r13 + 0x84]
    0x66, 0x41, 0x3B, 0x85, 0x8C, 0x00, 0x00, 0x00,         // 238: cmp ax, word [r13 + 0x8C]
    0x75, 0x01,                                             // 240: jne .Lbad
    0xC3,                                                   // 242: ret
    0x41, 0xFF, 0x45, 0x74,                                 // 243: .bad: inc dword [r13 + 0x74]
    0xC3,                                                   // 247: ret
    0x49, 0x8D, 0xB5, 0x00, 0x05, 0x00, 0x00,               // 248: bump: lea rsi, [r13 + 0x500] ; its pattern, one more
    0xB9, 0x40, 0x00, 0x00, 0x00,                           // 24f: mov ecx, 64
    0x48, 0xFF, 0x44, 0xCE, 0xF8,                           // 254: .next: inc qword [rsi + 8*rcx - 8]
    0xE2, 0xF9,                                             // 259: loop .Lnext
    0xC5, 0xFE, 0x6F, 0x06,                                 // 25b: load: vmovdqu ymm0, [rsi + 0x0]
    0xC5, 0xFE, 0x6F, 0x4E, 0x20,                           // 25f: vmovdqu ymm1, [rsi + 0x20]
    0xC5, 0xFE, 0x6F, 0x56, 0x40,                           // 264: vmovdqu ymm2, [rsi + 0x40]
    0xC5, 0xFE, 0x6F, 0x5E, 0x60,                           // 269: vmovdqu ymm3, [rsi + 0x60]
    0xC5, 0xFE, 0x6F, 0xA6, 0x80, 0x00, 0x00, 0x00,         // 26e: vmovdqu ymm4, [rsi + 0x80]
    0xC5, 0xFE, 0x6F, 0xAE, 0xA0, 0x00, 0x00, 0x00,         // 276: vmovdqu ymm5, [rsi + 0xa0]
    0xC5, 0xFE, 0x6F, 0xB6, 0xC0, 0x00, 0x00, 0x00,         // 27e: vmovdqu ymm6, [rsi + 0xc0]
    0xC5, 0xFE, 0x6F, 0xBE, 0xE0, 0x00, 0x00, 0x00,         // 286: vmovdqu ymm7, [rsi + 0xe0]
    0xC5, 0x7E, 0x6F, 0x86, 0x00, 0x01, 0x00, 0x00,         // 28e: vmovdqu ymm8, [rsi + 0x100]
    0xC5, 0x7E, 0x6F, 0x8E, 0x20, 0x01, 0x00, 0x00,         // 296: vmovdqu ymm9, [rsi + 0x120]
    0xC5, 0x7E, 0x6F, 0x96, 0x40, 0x01, 0x00, 0x00,         // 29e: vmovdqu ymm10, [rsi + 0x140]
    0xC5, 0x7E, 0x6F, 0x9E, 0x60, 0x01, 0x00, 0x00,         // 2a6: vmovdqu ymm11, [rsi + 0x160]
    0xC5, 0x7E, 0x6F, 0xA6, 0x80, 0x01, 0x00, 0x00,         // 2ae: vmovdqu ymm12, [rsi + 0x180]
    0xC5, 0x7E, 0x6F, 0xAE, 0xA0, 0x01, 0x00, 0x00,         // 2b6: vmovdqu ymm13, [rsi + 0x1a0]
    0xC5, 0x7E, 0x6F, 0xB6, 0xC0, 0x01, 0x00, 0x00,         // 2be: vmovdqu ymm14, [rsi + 0x1c0]
    0xC5, 0x7E, 0x6F, 0xBE, 0xE0, 0x01, 0x00, 0x00,         // 2c6: vmovdqu ymm15, [rsi + 0x1e0]
    0xC3,                                                   // 2ce: ret
    0xC5, 0xFE, 0x7F, 0x07,                                 // 2cf: store: vmovdqu [rdi + 0x0], ymm0
    0xC5, 0xFE, 0x7F, 0x4F, 0x20,                           // 2d3: vmovdqu [rdi + 0x20], ymm1
    0xC5, 0xFE, 0x7F, 0x57, 0x40,                           // 2d8: vmovdqu [rdi + 0x40], ymm2
    0xC5, 0xFE, 0x7F, 0x5F, 0x60,                           // 2dd: vmovdqu [rdi + 0x60], ymm3
    0xC5, 0xFE, 0x7F, 0xA7, 0x80, 0x00, 0x00, 0x00,         // 2e2: vmovdqu [rdi + 0x80], ymm4
    0xC5, 0xFE, 0x7F, 0xAF, 0xA0, 0x00, 0x00, 0x00,         // 2ea: vmovdqu [rdi + 0xa0], ymm5
    0xC5, 0xFE, 0x7F, 0xB7, 0xC0, 0x00, 0x00, 0x00,         // 2f2: vmovdqu [rdi + 0xc0], ymm6
    0xC5, 0xFE, 0x7F, 0xBF, 0xE0, 0x00, 0x00, 0x00,         // 2fa: vmovdqu [rdi + 0xe0], ymm7
    0xC5, 0x7E, 0x7F, 0x87, 0x00, 0x01, 0x00, 0x00,         // 302: vmovdqu [rdi + 0x100], ymm8
    0xC5, 0x7E, 0x7F, 0x8F, 0x20, 0x01, 0x00, 0x00,         // 30a: vmovdqu [rdi + 0x120], ymm9
    0xC5, 0x7E, 0x7F, 0x97, 0x40, 0x01, 0x00, 0x00,         // 312: vmovdqu [rdi + 0x140], ymm10
    0xC5, 0x7E, 0x7F, 0x9F, 0x60, 0x01, 0x00, 0x00,         // 31a: vmovdqu [rdi + 0x160], ymm11
    0xC5, 0x7E, 0x7F, 0xA7, 0x80, 0x01, 0x00, 0x00,         // 322: vmovdqu [rdi + 0x180], ymm12
    0xC5, 0x7E, 0x7F, 0xAF, 0xA0, 0x01, 0x00, 0x00,         // 32a: vmovdqu [rdi + 0x1a0], ymm13
    0xC5, 0x7E, 0x7F, 0xB7, 0xC0, 0x01, 0x00, 0x00,         // 332: vmovdqu [rdi + 0x1c0], ymm14
    0xC5, 0x7E, 0x7F, 0xBF, 0xE0, 0x01, 0x00, 0x00,         // 33a: vmovdqu [rdi + 0x1e0], ymm15
    0xC3,                                                   // 342: ret
    0xB9, 0x30, 0x08, 0x00, 0x00,                           // 343: send: mov ecx, 0x830 ; to its peer, vector 0x40
    0x44, 0x89, 0xF2,                                       // 348: mov edx, r14d
    0xB8, 0x40, 0x00, 0x00, 0x00,                           // 34b: mov eax, 0x40
    0x0F, 0x30,                                             // 350: wrmsr
    0xC3,                                                   // 352: ret
    0xFB,                                                   // 353: wait: sti ; until its peer's IPI
    0xF4,                                                   // 354: hlt
    0xFA,                                                   // 355: cli
    0x41, 0x83, 0x7D, 0x78, 0x00,                           // 356: cmp dword [r13 + 0x78], 0
    0x74, 0xF6,                                             // 35b: je wait
    0x41, 0xC7, 0x45, 0x78, 0x00, 0x00, 0x00, 0x00,         // 35d: mov dword [r13 + 0x78], 0
    0xC3,                                                   // 365: ret
    0x41, 0xFF, 0x45, 0x08,                                 // 366: ud: inc dword [r13 + 0x08] ; counted, and past it
    0x48, 0x83, 0x04, 0x24, 0x03,                           // 36a: add qword [rsp], 3
    0x48, 0xCF,                                             // 36f: iretq
    0x41, 0xFF, 0x45, 0x0C,                                 // 371: gp: inc dword [r13 + 0x0C] ; counted, and past it
    0x48, 0x83, 0xC4, 0x08,                                 // 375: add rsp, 8
    0x48, 0x83, 0x04, 0x24, 0x03,                           // 379: add qword [rsp], 3
    0x48, 0xCF,                                             // 37e: iretq
    0x41, 0xC7, 0x45, 0x78, 0x01, 0x00, 0x00, 0x00,         // 380: ipi: mov dword [r13 + 0x78], 1 ; its peer is done
    0x50,                                                   // 388: push rax
    0x51,                                                   // 389: push rcx
    0x52,                                                   // 38a: push rdx
    0xB9, 0x0B, 0x08, 0x00, 0x00,                           // 38b: mov ecx, 0x80B ; EOI
    0x31, 0xC0,                                             // 390: xor eax, eax
    0x31, 0xD2,                                             // 392: xor edx, edx
    0x0F, 0x30,                                             // 394: wrmsr
    0x5A,                                                   // 396: pop rdx
    0x59,                                                   // 397: pop rcx
    0x58,                                                   // 398: pop rax
    0x48, 0xCF,                                             // 399: iretq
    0x66, 0x89, 0x07,                                       // 39b: gate: mov word [rdi], ax ; a gate for rax
    0x66, 0xC7, 0x47, 0x02, 0x08, 0x00,                     // 39e: mov word [rdi + 2], 0x08
    0x66, 0xC7, 0x47, 0x04, 0x00, 0x8E,                     // 3a4: mov word [rdi + 4], 0x8E00
    0x48, 0xC1, 0xE8, 0x10,                                 // 3aa: shr rax, 16
    0x66, 0x89, 0x47, 0x06,                                 // 3ae: mov word [rdi + 6], ax
    0x48, 0xC1, 0xE8, 0x10,                                 // 3b2: shr rax, 16
    0x89, 0x47, 0x08,                                       // 3b6: mov dword [rdi + 8], eax
    0xC7, 0x47, 0x0C, 0x00, 0x00, 0x00, 0x00,               // 3b9: mov dword [rdi + 12], 0
    0xC3,                                                   // 3c0: ret
    0x0F, 0x04,                                             // 3c1: idtr: dw 0x41 * 16 - 1 ; gates to 0x40
    0x00, 0x60, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,         // 3c3: dq 0x6000
];

/// The second CPU's start, at `SMP_AP_AT`: the smp guest's way to long
/// mode, and into `AVX_CODE` at its second way in.
const AVX_AP_CODE: &[u8] = &[
    0xFA,                                                   // 00: ap16: cli ; real mode, at 0x9000
    0x31, 0xC0,                                             // 01: xor ax, ax
    0x8E, 0xD8,                                             // 03: mov ds, ax
    0x66, 0x0F, 0x01, 0x16, 0x62, 0x90,                     // 05: o32 lgdt [gdtr]
    0x0F, 0x20, 0xC0,                                       // 0b: mov eax, cr0
    0x0C, 0x01,                                             // 0e: or al, 1 ; PE
    0x0F, 0x22, 0xC0,                                       // 10: mov cr0, eax
    0x66, 0xEA, 0x1B, 0x90, 0x00, 0x00, 0x28, 0x00,         // 13: jmp dword 0x28:ap32
    0x66, 0xB8, 0x10, 0x00,                                 // 1b: ap32: mov ax, 0x10
    0x8E, 0xD8,                                             // 1f: mov ds, eax
    0x8E, 0xC0,                                             // 21: mov es, eax
    0x8E, 0xD0,                                             // 23: mov ss, eax
    0x0F, 0x20, 0xE0,                                       // 25: mov eax, cr4
    0x83, 0xC8, 0x20,                                       // 28: or eax, 0x20 ; PAE
    0x0F, 0x22, 0xE0,                                       // 2b: mov cr4, eax
    0xB8, 0x00, 0x20, 0x00, 0x00,                           // 2e: mov eax, 0x2000 ; the first CPU's PML4
    0x0F, 0x22, 0xD8,                                       // 33: mov cr3, eax
    0xB9, 0x80, 0x00, 0x00, 0xC0,                           // 36: mov ecx, 0xC0000080 ; EFER.LME
    0x0F, 0x32,                                             // 3b: rdmsr
    0x0D, 0x00, 0x01, 0x00, 0x00,                           // 3d: or eax, 0x100
    0x0F, 0x30,                                             // 42: wrmsr
    0x0F, 0x20, 0xC0,                                       // 44: mov eax, cr0
    0x0D, 0x00, 0x00, 0x00, 0x80,                           // 47: or eax, 0x80000000 ; PG: long mode
    0x0F, 0x22, 0xC0,                                       // 4c: mov cr0, eax
    0xEA, 0x56, 0x90, 0x00, 0x00, 0x08, 0x00,               // 4f: jmp 0x08:ap64
    0xBC, 0x00, 0xE0, 0x00, 0x00,                           // 56: ap64: mov esp, 0xE000
    0xB8, 0x02, 0x80, 0x00, 0x00,                           // 5b: mov eax, 0x8002 ; the second's way in
    0xFF, 0xE0,                                             // 60: jmp rax
    0x2F, 0x00,                                             // 62: gdtr: dw 6 * 8 - 1 ; six entries
    0x00, 0x10, 0x00, 0x00,                                 // 64: dd 0x1000
];


/* What each CPU leaves at its results -- the first's at `RESULTS`, the
 * second's 0x800 bytes on: leaf 1's ECX before OSXSAVE and with it at +0
 * and +4; its #UDs and #GPs at +8 and +0xC; XCR0 as it started, after the
 * five refused and after its own at +0x10, +0x18 and +0x20; leaf 0xD's
 * subleaf 0 under the first and the last at +0x28 and +0x38, subleaves 1
 * and 2 at +0x48 and +0x58; leaf 7's EBX and ECX at +0x68; its turns and
 * those that found anything it had not left at +0x70 and +0x74; 'AVX!' at
 * +0x7C once done; and YMM0-15 as it started at +0x100. What the host
 * gives it: its MXCSR and control word at +0x88 and +0x8C, and its first
 * pattern at +0x500. */
const AVX_RESULTS: [u64; 2] = [RESULTS, RESULTS + 0x800];
const AVX_LEAF1: u64 = 0x00;
const AVX_UD: u64 = 0x08;
const AVX_GP: u64 = 0x0C;
const AVX_XCR0: u64 = 0x10;
const AVX_LEAF_D0: u64 = 0x28;
const AVX_LEAF_D1: u64 = 0x48;
const AVX_LEAF_D2: u64 = 0x58;
const AVX_LEAF7: u64 = 0x68;
const AVX_TURNS: u64 = 0x70;
const AVX_WRONG: u64 = 0x74;
const AVX_DONE: u64 = 0x7C;
const AVX_MXCSR: u64 = 0x88;
const AVX_FCW: u64 = 0x8C;
const AVX_FIRST: u64 = 0x100;
const AVX_PATTERN: u64 = 0x500;
const AVX_MARK: u32 = u32::from_le_bytes(*b"AVX!");
/// YMM0-15: sixteen registers of 32 bytes, 64 words.
const AVX_WORDS: u64 = 64;
const AVX_TURNS_EACH: u32 = 64;
/// Each CPU's own: its first pattern's first word -- a word each counts up
/// from -- its MXCSR, rounding down and up, and its x87 control word,
/// double and single precision.
const AVX_CPUS: [(u64, u32, u16); 2] =
    [(0x1111_1111_0000_0000, 0x3F80, 0x027F), (0x2222_2222_0000_0000, 0x5F80, 0x007F)];
/// The XSETBVs each CPU runs that a CPU refuses: one with OSXSAVE clear, a
/// #UD, and five a #GP.
const AVX_REFUSED: u64 = 6;
/// Leaf 1 ECX: XSAVE, OSXSAVE and AVX; leaf 0xD subleaf 1 EAX: XSAVEC, and
/// what is not offered -- XSAVES and XFD.
const LEAF1_XSAVE: u32 = 1 << 26;
const LEAF1_OSXSAVE: u32 = 1 << 27;
const LEAF1_AVX: u32 = 1 << 28;
const LEAF_D1_XSAVEC: u32 = 1 << 1;
const LEAF_D1_NOT_OFFERED: u32 = (1 << 3) | (1 << 4);
/// XCR0 out of reset, and as each CPU makes it: the x87, SSE and AVX.
const XCR0_RESET: u64 = 1;
const XCR0_AVX: u64 = 7;
/// XSAVE's area for the x87 and SSE alone, and with AVX's after them.
const XSAVE_LEGACY: u32 = 576;
const XSAVE_WITH_AVX: u32 = 832;
const AVX_BUDGET_MS: u64 = 10_000;

/// One CPU of the avx guest, on a task of its own: what it ran on, what its
/// run loop counted, and how many of its entries put its registers back
/// into a CPU that held the other's.
struct AvxCpu {
    guest: Arc<LinuxGuest>,
    /// Its one CPU, in a vector of its own (`second_cpu`).
    cpus: Vec<GuestCpu>,
    machine: Arc<Machine>,
    deadline: u64,
    ran: Arc<kcore::sync::Mutex<(Counts, u64)>>,
    /// The host's SIMD section before every entry, for the avx guest.
    sections: Option<Arc<Sections>>,
}

fn avx_cpu(run: AvxCpu) {
    let AvxCpu { guest, mut cpus, machine, deadline, ran, sections } = run;
    if let Some(cpu) = cpus.first_mut() {
        let counts = match &sections {
            Some(sections) => guest.run(cpu, &machine, deadline, &**sections),
            None => guest.run(cpu, &machine, deadline, &Quiet),
        };
        *ran.lock() = (counts, cpu.backend_mut().fp_loads());
    }
    /* Its CPU goes in this task, before the guest: under VT-x the VMCS is
     * cleared off its host CPU from task context. */
    drop(cpus);
}

/// What one CPU of the avx guest left, read out of its results.
struct AvxSeen {
    leaf1: [u32; 2],
    ud: u32,
    gp: u32,
    xcr0: [u64; 3],
    leaf_d0: [[u32; 4]; 2],
    leaf_d1: [u32; 4],
    leaf_d2: [u32; 4],
    leaf7: [u32; 2],
    turns: u32,
    wrong: u32,
    done: u32,
    /// The words of YMM0-15 as it started that were not 0.
    first_set: u64,
}

fn avx_seen(m: &GuestMemory, at: u64) -> Result<AvxSeen> {
    let four = |a: u64| -> Result<[u32; 4]> {
        Ok([m.read_obj(a)?, m.read_obj(a + 4)?, m.read_obj(a + 8)?, m.read_obj(a + 12)?])
    };
    let mut first_set = 0;
    for w in 0..AVX_WORDS {
        if m.read_obj::<u64>(at + AVX_FIRST + w * 8)? != 0 {
            first_set += 1;
        }
    }
    Ok(AvxSeen {
        leaf1: [m.read_obj(at + AVX_LEAF1)?, m.read_obj(at + AVX_LEAF1 + 4)?],
        ud: m.read_obj(at + AVX_UD)?,
        gp: m.read_obj(at + AVX_GP)?,
        xcr0: [m.read_obj(at + AVX_XCR0)?, m.read_obj(at + AVX_XCR0 + 8)?, m.read_obj(at + AVX_XCR0 + 16)?],
        leaf_d0: [four(at + AVX_LEAF_D0)?, four(at + AVX_LEAF_D0 + 16)?],
        leaf_d1: four(at + AVX_LEAF_D1)?,
        leaf_d2: four(at + AVX_LEAF_D2)?,
        leaf7: [m.read_obj(at + AVX_LEAF7)?, m.read_obj(at + AVX_LEAF7 + 4)?],
        turns: m.read_obj(at + AVX_TURNS)?,
        wrong: m.read_obj(at + AVX_WRONG)?,
        done: m.read_obj(at + AVX_DONE)?,
        first_set,
    })
}

/// Run the avx guest: its two CPUs each on a task of its own, both on the
/// CPU this runs on.
#[inline(never)]
fn run_avx(machine: &Arc<Machine>, out: &mut dyn Write) -> bool {
    let _ = writeln!(out, "hv: guest {} -- {}", AVX_NAME, AVX_ABOUT);
    let fail = |out: &mut dyn Write, why: &str| {
        let _ = writeln!(out, "hv: guest {} FAILED -- {}", AVX_NAME, why);
        false
    };
    if hvarch::x86::fp::offered() & hvarch::x86::fp::XCR0_AVX == 0 {
        return fail(out, "this CPU has no AVX state to switch for a guest");
    }
    let Some(doorbells) = Doorbells::new(2) else { return fail(out, "out of memory") };
    let (guest, mut cpus) = match LinuxGuest::new(machine, MEMORY, false, 2, Arc::new(doorbells), true, false) {
        Ok(made) => made,
        Err(e) => return fail(out, &alloc::format!("could not be made: {}", e)),
    };
    let Some(ap) = second_cpu(&mut cpus) else { return fail(out, "no second CPU") };
    let Some(bsp) = cpus.first_mut() else { return fail(out, "no first CPU") };
    let m = guest.memory();
    let board = smp_board(m, &mut *bsp, AVX_CODE, AVX_AP_CODE).and_then(|_| {
        for (&at, &(first, mxcsr, fcw)) in AVX_RESULTS.iter().zip(AVX_CPUS.iter()) {
            for w in 0..AVX_WORDS {
                m.write_obj(at + AVX_PATTERN + w * 8, &(first + w))?;
            }
            m.write_obj(at + AVX_MXCSR, &mxcsr)?;
            m.write_obj(at + AVX_FCW, &fcw)?;
        }
        Ok(())
    });
    if let Err(e) = board {
        return fail(out, &alloc::format!("could not be made: {}", e));
    }
    let guest = Arc::new(guest);
    let (Some(ran0), Some(ran1)) =
        (kcore::sync::Mutex::new((Counts::default(), 0)), kcore::sync::Mutex::new((Counts::default(), 0)))
    else {
        return fail(out, "out of memory");
    };
    let ran = [Arc::new(ran0), Arc::new(ran1)];
    let sections = Arc::new(Sections {
        key: crypto::ChaCha20Poly1305::new(&[0x5A; crypto::KEY_LEN]),
        sealed: core::sync::atomic::AtomicU64::new(0),
    });

    /* Both on this CPU: the second first, waiting for its start-up IPI, so
     * that the first never starts a CPU that has no task. */
    let here = CpuSet::one(kcore::cpu::id() as usize);
    let start = time::boot_time_ns();
    let deadline = start.saturating_add(AVX_BUDGET_MS * kcore::consts::NS_PER_MS);
    let second = AvxCpu { guest: guest.clone(), cpus: ap, machine: machine.clone(), deadline, ran: ran[1].clone(),
                          sections: Some(sections.clone()) };
    let Some(second) = kcore::task::spawn_on_with("hv/avx/cpu1", here, second, avx_cpu) else {
        return fail(out, "no task for its second CPU");
    };
    let first = AvxCpu { guest: guest.clone(), cpus, machine: machine.clone(), deadline, ran: ran[0].clone(),
                         sections: Some(sections.clone()) };
    let first = kcore::task::spawn_on_with("hv/avx/cpu0", here, first, avx_cpu);
    if first.is_none() {
        guest.stop(GuestStop::Requested);
    }
    /* Dropping each handle waits for its task. */
    drop(second);
    let Some(first) = first else { return fail(out, "no task for its first CPU") };
    drop(first);
    let ns = time::boot_time_ns().saturating_sub(start);
    let (counts, loads): ([Counts; 2], [u64; 2]) = {
        let (a, b) = (*ran[0].lock(), *ran[1].lock());
        ([a.0, b.0], [a.1, b.1])
    };
    let stopped = guest.take_stopped()
        .unwrap_or(Stopped { stop: GuestStop::Requested, cpu: 0, dump: String::new() });
    if let GuestStop::Refused(Refusal::NotOn(cpu)) = stopped.stop {
        let _ = writeln!(out, "hv: guest {} not run -- the extension is not on for cpu {}: hv on first", AVX_NAME, cpu);
        return false;
    }
    let hosts: alloc::vec::Vec<Option<u32>> = guest.cpu_states().iter().map(|&(_, h)| h).collect();
    let on = |c: Option<&Option<u32>>| match c {
        Some(Some(h)) => alloc::format!("cpu {}", h),
        _ => String::from("no cpu"),
    };
    let _ = writeln!(out, "  ran on     {} and {}, {} us", on(hosts.first()), on(hosts.get(1)),
                     ns / kcore::consts::NS_PER_US);
    let _ = writeln!(out, "  exits      cpu 0: {} ({} XSETBV, {} refused; {} IPIs sent, {} hlt); cpu 1: {} ({} XSETBV, \
                           {} refused; {} IPIs sent, {} hlt)",
                     counts[0].exits, counts[0].xsetbv, counts[0].xsetbv_refused, counts[0].ipi_sent, counts[0].hlt,
                     counts[1].exits, counts[1].xsetbv, counts[1].xsetbv_refused, counts[1].ipi_sent, counts[1].hlt);
    let _ = writeln!(out, "  registers  put back into the CPU {} times for cpu 0, {} for cpu 1", loads[0], loads[1]);
    let sealed = sections.sealed.load(core::sync::atomic::Ordering::Relaxed);
    let lent = kcore::simd::features();
    let _ = writeln!(out, "  sections   {} of the host's before the entries, ChaCha20-Poly1305 over {} bytes, the \
                           vector unit lent them {:#x}", sealed, AVX_SECTION_BYTES, lent);
    let mut says = String::new();
    let _ = describe_stop(&stopped.stop, 2, AVX_BUDGET_MS, &mut says);
    let _ = writeln!(out, "  stopped    {}", says);

    /* What the sections were there for: a section between a CPU's exit and
     * its own next entry, at every one of its turns at least -- with the
     * vector registers lent them, or they tested nothing. */
    let sections_ran = if lent == 0 {
        Err(String::from("the host lends its sections no vector unit: they used no register a guest has"))
    } else if sealed < 2 * u64::from(AVX_TURNS_EACH) {
        Err(alloc::format!("{} sections of the host's ran, fewer than the CPUs' {} turns", sealed,
                           2 * AVX_TURNS_EACH))
    } else {
        Ok(())
    };
    match sections_ran.and_then(|()| check_avx(guest.memory(), &stopped, &counts, loads, &hosts)) {
        Ok(checked) => {
            let _ = writeln!(out, "  checked    {}", checked);
            let _ = writeln!(out, "hv: guest {} ok", AVX_NAME);
            true
        }
        Err(why) => {
            let _ = writeln!(out, "hv: guest {} FAILED -- {}", AVX_NAME, why);
            let _ = writeln!(out, "  cpu {} as it stopped:", stopped.cpu);
            let _ = out.write_str(&stopped.dump);
            false
        }
    }
}

/// Both CPUs ran on one host CPU to their halt; each was told XSAVE and
/// AVX, and OSXSAVE once its CR4 had it; its XSETBV with OSXSAVE clear was
/// a #UD, the five a CPU refuses a #GP each, its XCR0 out of reset 1 and
/// still after them, and 7 after its own; leaf 0xD gave the x87, SSE and
/// AVX, the area's size for its XCR0 and for all -- 576 and 832 -- no
/// XSAVES, and AVX's component at 576, 256 bytes long; YMM0-15 were 0 as it
/// started, though the other CPU's pattern had been in the CPU's registers;
/// and at every one of its turns it found its registers as it had left
/// them, put back by the host each time the other had had the CPU.
fn check_avx(m: &GuestMemory, stopped: &Stopped, counts: &[Counts; 2], loads: [u64; 2], hosts: &[Option<u32>])
    -> core::result::Result<String, String>
{
    let unread = |e: hvarch::Error| alloc::format!("its results cannot be read: {}", e);
    let seen = [avx_seen(m, AVX_RESULTS[0]).map_err(unread)?, avx_seen(m, AVX_RESULTS[1]).map_err(unread)?];
    let host = hosts.first().copied().flatten();
    if host.is_none() || hosts.get(1).copied().flatten() != host {
        return Err(alloc::format!("its CPUs ran on {:?}: not one host CPU, where each would find the other's \
                                   registers in it", hosts));
    }
    for (i, s) in seen.iter().enumerate() {
        if !matches!(stopped.stop, GuestStop::Halted { .. }) || s.done != AVX_MARK {
            return Err(alloc::format!("cpu {} did not run to its halt: its mark is {:#x}, {} turns", i, s.done,
                                      s.turns));
        }
    }
    for (i, s) in seen.iter().enumerate() {
        let told = s.leaf1[0] & (LEAF1_XSAVE | LEAF1_OSXSAVE | LEAF1_AVX);
        let with = s.leaf1[1] & (LEAF1_XSAVE | LEAF1_OSXSAVE | LEAF1_AVX);
        if told != LEAF1_XSAVE | LEAF1_AVX || with != LEAF1_XSAVE | LEAF1_OSXSAVE | LEAF1_AVX {
            return Err(alloc::format!("cpu {}'s leaf 1 ECX was {:#x} before CR4.OSXSAVE and {:#x} with it: wanted \
                                       XSAVE and AVX, and OSXSAVE only with CR4's", i, s.leaf1[0], s.leaf1[1]));
        }
    }
    for (i, s) in seen.iter().enumerate() {
        if s.ud != 1 || s.gp != 5 {
            return Err(alloc::format!("cpu {}'s XSETBVs took {} #UDs and {} #GPs: wanted one, with CR4.OSXSAVE \
                                       clear, and five", i, s.ud, s.gp));
        }
        if s.xcr0 != [XCR0_RESET, XCR0_RESET, XCR0_AVX] {
            return Err(alloc::format!("cpu {}'s XCR0 was {:#x} as it started, {:#x} after the refused XSETBVs and \
                                       {:#x} after its own: wanted 1, 1 and 7", i, s.xcr0[0], s.xcr0[1], s.xcr0[2]));
        }
    }
    /* What is offered -- PKRU among it, where the CPU switches that -- and
     * the area's size for all of it: AVX's end, or PKRU's past it, at the
     * offset the host's CPUID gives it. */
    let offered = hvarch::x86::fp::offered();
    let all = if offered & hvarch::x86::fp::XCR0_PKRU != 0 {
        hvarch::x86::cpu::cpuid_count(0xD, 9)
            .map_or(XSAVE_WITH_AVX, |c| XSAVE_WITH_AVX.max(c.ebx.saturating_add(c.eax)))
    } else {
        XSAVE_WITH_AVX
    };
    for (i, s) in seen.iter().enumerate() {
        let want = [[offered as u32, XSAVE_LEGACY, all, 0], [offered as u32, XSAVE_WITH_AVX, all, 0]];
        let compacted = if s.leaf_d1[0] & LEAF_D1_XSAVEC != 0 { XSAVE_WITH_AVX } else { 0 };
        if s.leaf_d0 != want || s.leaf_d1[0] & LEAF_D1_NOT_OFFERED != 0 || s.leaf_d1[1..] != [compacted, 0, 0]
            || s.leaf_d2 != [256, XSAVE_LEGACY, 0, 0]
        {
            return Err(alloc::format!("cpu {}'s leaf 0xD: subleaf 0 {:x?} under XCR0 1 and {:x?} under 7, subleaf 1 \
                                       {:x?}, subleaf 2 {:x?}", i, s.leaf_d0[0], s.leaf_d0[1], s.leaf_d1,
                                      s.leaf_d2));
        }
    }
    for (i, s) in seen.iter().enumerate() {
        if s.first_set != 0 {
            return Err(alloc::format!("cpu {} found {} words of YMM0-15 not 0 as it started: another's registers", i,
                                      s.first_set));
        }
    }
    for (i, s) in seen.iter().enumerate() {
        if s.turns != AVX_TURNS_EACH || s.wrong != 0 {
            return Err(alloc::format!("cpu {} found its YMM registers, MXCSR or control word other than it left them \
                                       at {} of its {} turns", i, s.wrong, s.turns));
        }
    }
    for (i, c) in counts.iter().enumerate() {
        let taken = c.xsetbv.saturating_sub(c.xsetbv_refused);
        if taken != 1 || c.xsetbv_refused + 1 < AVX_REFUSED || c.xsetbv_refused > AVX_REFUSED {
            return Err(alloc::format!("cpu {}'s run loop performed {} XSETBVs and refused {}: wanted its own taken, \
                                       and the five a CPU refuses -- and the one with OSXSAVE clear, where the CPU \
                                       did not fault it first", i, c.xsetbv, c.xsetbv_refused));
        }
    }
    for (i, &n) in loads.iter().enumerate() {
        if n < u64::from(AVX_TURNS_EACH) {
            return Err(alloc::format!("cpu {}'s registers were put back into the CPU {} times, fewer than its {} \
                                       turns: the CPUs did not take turns on it", i, n, AVX_TURNS_EACH));
        }
    }
    let avx2 = seen[0].leaf7[0] & (1 << 5) != 0;
    Ok(alloc::format!("XSAVE and AVX offered{}, OSXSAVE with CR4's, XCR0 1 to 7, the six XSETBVs a CPU refuses \
                       refused, leaf 0xD's sizes 576 and 832; YMM0-15 0 at each CPU's start, and its YMM registers, \
                       MXCSR and control word its own at all {} of its turns, put back {} and {} times",
                      if avx2 { " (AVX2 too)" } else { "" }, AVX_TURNS_EACH, loads[0], loads[1]))
}

/* ---- tscaux: a guest's TSC_AUX its own; RDTSCP, RDPID and INVPCID ---- */

const TSCAUX_NAME: &str = "tscaux";
const TSCAUX_ABOUT: &str = "two VMs on one CPU, one after the other: each reads its TSC_AUX by RDTSCP, RDPID and RDMSR \
                            as it starts, writes a value of its own and reads it back each way, has a write of bit 32 \
                            refused, and runs INVPCID of every type -- each where its CPUID offers it, a #UD where it \
                            does not -- and neither reads the other's";

/* A Linux guest's CPU, one, in long mode with an IDT of its own, whose #UD
 * and #GP handlers note the vector -- a #GP's error code above it -- and go
 * on past the step that faulted, the address each step leaves at +0xF0. Its
 * IDT ends at gate 13, so an exception of a later vector comes in as a #GP
 * whose error code names that vector's gate: a step's #GP is its #GP(0)
 * alone. It reads what its CPUID offers --
 * 0x8000_0001's EDX, leaf 7's EBX and ECX -- then its TSC_AUX by RDTSCP, by
 * RDPID and by RDMSR; writes the host's word at +0x100 into it; reads the
 * TSC, then the TSC and TSC_AUX by RDTSCP, then the TSC; reads TSC_AUX by
 * RDPID and by RDMSR again; writes it with bit 32 set as well -- a #GP -- and
 * reads it by RDMSR once more; runs INVPCID of types 0 to 3 on a descriptor
 * of PCID 0 and the host's address at +0x108, and of type 4, which is none;
 * leaves its mark and halts. Each step's value, and the vector it faulted
 * with (`Fault`) or 0, a quadword each from `RESULTS` on. Assembled from
 * this source with clang, the offsets in the comments its listing's. */
const TSCAUX_CODE: &[u8] = &[
    0x48, 0x8D, 0x05, 0x31, 0x02, 0x00, 0x00,               // 00: start: lea rax, [rip + ud] ; gate 6, #UD
    0xBF, 0x60, 0xA0, 0x00, 0x00,                           // 07: mov edi, 0xA060
    0xE8, 0x5B, 0x02, 0x00, 0x00,                           // 0c: call gate
    0x48, 0x8D, 0x05, 0x2D, 0x02, 0x00, 0x00,               // 11: lea rax, [rip + gp] ; gate 13, #GP
    0xBF, 0xD0, 0xA0, 0x00, 0x00,                           // 18: mov edi, 0xA0D0
    0xE8, 0x4A, 0x02, 0x00, 0x00,                           // 1d: call gate
    0x0F, 0x01, 0x1D, 0x69, 0x02, 0x00, 0x00,               // 22: lidt [rip + idtr]
    0x41, 0xBD, 0x00, 0x70, 0x00, 0x00,                     // 29: mov r13d, 0x7000 ; its results
    0x4D, 0x8B, 0xA5, 0x00, 0x01, 0x00, 0x00,               // 2f: mov r12, qword [r13 + 0x100] ; its pattern
    0xB8, 0x01, 0x00, 0x00, 0x80,                           // 36: mov eax, 0x80000001 ; what its CPUID offers
    0x0F, 0xA2,                                             // 3b: cpuid
    0x41, 0x89, 0x95, 0xC8, 0x00, 0x00, 0x00,               // 3d: mov dword [r13 + 0xC8], edx ; RDTSCP
    0xB8, 0x07, 0x00, 0x00, 0x00,                           // 44: mov eax, 7
    0x31, 0xC9,                                             // 49: xor ecx, ecx
    0x0F, 0xA2,                                             // 4b: cpuid
    0x41, 0x89, 0x9D, 0xD0, 0x00, 0x00, 0x00,               // 4d: mov dword [r13 + 0xD0], ebx ; INVPCID
    0x41, 0x89, 0x8D, 0xD8, 0x00, 0x00, 0x00,               // 54: mov dword [r13 + 0xD8], ecx ; RDPID
    0x48, 0x8D, 0x05, 0x0E, 0x00, 0x00, 0x00,               // 5b: lea rax, [rip + .L1] ; 1: RDTSCP, as it starts
    0x49, 0x89, 0x85, 0xF0, 0x00, 0x00, 0x00,               // 62: mov qword [r13 + 0xF0], rax
    0x0F, 0x01, 0xF9,                                       // 69: rdtscp
    0x49, 0x89, 0x4D, 0x00,                                 // 6c: mov qword [r13 + 0x00], rcx
    0x49, 0x8D, 0x7D, 0x08,                                 // 70: .1: lea rdi, [r13 + 0x08]
    0xE8, 0xA9, 0x01, 0x00, 0x00,                           // 74: call took
    0x48, 0x8D, 0x05, 0x0F, 0x00, 0x00, 0x00,               // 79: lea rax, [rip + .L2] ; 2: RDPID
    0x49, 0x89, 0x85, 0xF0, 0x00, 0x00, 0x00,               // 80: mov qword [r13 + 0xF0], rax
    0xF3, 0x0F, 0xC7, 0xF8,                                 // 87: rdpid rax
    0x49, 0x89, 0x45, 0x10,                                 // 8b: mov qword [r13 + 0x10], rax
    0x49, 0x8D, 0x7D, 0x18,                                 // 8f: .2: lea rdi, [r13 + 0x18]
    0xE8, 0x8A, 0x01, 0x00, 0x00,                           // 93: call took
    0x48, 0x8D, 0x05, 0x19, 0x00, 0x00, 0x00,               // 98: lea rax, [rip + .L3] ; 3: RDMSR of TSC_AUX
    0x49, 0x89, 0x85, 0xF0, 0x00, 0x00, 0x00,               // 9f: mov qword [r13 + 0xF0], rax
    0xB9, 0x03, 0x01, 0x00, 0xC0,                           // a6: mov ecx, 0xC0000103
    0x0F, 0x32,                                             // ab: rdmsr
    0x48, 0xC1, 0xE2, 0x20,                                 // ad: shl rdx, 32
    0x48, 0x09, 0xD0,                                       // b1: or rax, rdx
    0x49, 0x89, 0x45, 0x20,                                 // b4: mov qword [r13 + 0x20], rax
    0x49, 0x8D, 0x7D, 0x28,                                 // b8: .3: lea rdi, [r13 + 0x28]
    0xE8, 0x61, 0x01, 0x00, 0x00,                           // bc: call took
    0x48, 0x8D, 0x05, 0x13, 0x00, 0x00, 0x00,               // c1: lea rax, [rip + .L4] ; 4: its pattern into it
    0x49, 0x89, 0x85, 0xF0, 0x00, 0x00, 0x00,               // c8: mov qword [r13 + 0xF0], rax
    0xB9, 0x03, 0x01, 0x00, 0xC0,                           // cf: mov ecx, 0xC0000103
    0x44, 0x89, 0xE0,                                       // d4: mov eax, r12d
    0x31, 0xD2,                                             // d7: xor edx, edx
    0x0F, 0x30,                                             // d9: wrmsr
    0x49, 0x8D, 0x7D, 0x30,                                 // db: .4: lea rdi, [r13 + 0x30]
    0xE8, 0x3E, 0x01, 0x00, 0x00,                           // df: call took
    0x48, 0x8D, 0x05, 0x33, 0x00, 0x00, 0x00,               // e4: lea rax, [rip + .L5] ; 5: RDTSC, RDTSCP, RDTSC
    0x49, 0x89, 0x85, 0xF0, 0x00, 0x00, 0x00,               // eb: mov qword [r13 + 0xF0], rax
    0x0F, 0x31,                                             // f2: rdtsc
    0x48, 0xC1, 0xE2, 0x20,                                 // f4: shl rdx, 32
    0x48, 0x09, 0xD0,                                       // f8: or rax, rdx
    0x49, 0x89, 0x45, 0x38,                                 // fb: mov qword [r13 + 0x38], rax
    0x0F, 0x01, 0xF9,                                       // ff: rdtscp
    0x48, 0xC1, 0xE2, 0x20,                                 // 102: shl rdx, 32
    0x48, 0x09, 0xD0,                                       // 106: or rax, rdx
    0x49, 0x89, 0x45, 0x40,                                 // 109: mov qword [r13 + 0x40], rax
    0x49, 0x89, 0x4D, 0x48,                                 // 10d: mov qword [r13 + 0x48], rcx
    0x0F, 0x31,                                             // 111: rdtsc
    0x48, 0xC1, 0xE2, 0x20,                                 // 113: shl rdx, 32
    0x48, 0x09, 0xD0,                                       // 117: or rax, rdx
    0x49, 0x89, 0x45, 0x50,                                 // 11a: mov qword [r13 + 0x50], rax
    0x49, 0x8D, 0x7D, 0x58,                                 // 11e: .5: lea rdi, [r13 + 0x58]
    0xE8, 0xFB, 0x00, 0x00, 0x00,                           // 122: call took
    0x48, 0x8D, 0x05, 0x0F, 0x00, 0x00, 0x00,               // 127: lea rax, [rip + .L6] ; 6: RDPID
    0x49, 0x89, 0x85, 0xF0, 0x00, 0x00, 0x00,               // 12e: mov qword [r13 + 0xF0], rax
    0xF3, 0x0F, 0xC7, 0xF8,                                 // 135: rdpid rax
    0x49, 0x89, 0x45, 0x60,                                 // 139: mov qword [r13 + 0x60], rax
    0x49, 0x8D, 0x7D, 0x68,                                 // 13d: .6: lea rdi, [r13 + 0x68]
    0xE8, 0xDC, 0x00, 0x00, 0x00,                           // 141: call took
    0x48, 0x8D, 0x05, 0x19, 0x00, 0x00, 0x00,               // 146: lea rax, [rip + .L7] ; 7: RDMSR
    0x49, 0x89, 0x85, 0xF0, 0x00, 0x00, 0x00,               // 14d: mov qword [r13 + 0xF0], rax
    0xB9, 0x03, 0x01, 0x00, 0xC0,                           // 154: mov ecx, 0xC0000103
    0x0F, 0x32,                                             // 159: rdmsr
    0x48, 0xC1, 0xE2, 0x20,                                 // 15b: shl rdx, 32
    0x48, 0x09, 0xD0,                                       // 15f: or rax, rdx
    0x49, 0x89, 0x45, 0x70,                                 // 162: mov qword [r13 + 0x70], rax
    0x49, 0x8D, 0x7D, 0x78,                                 // 166: .7: lea rdi, [r13 + 0x78]
    0xE8, 0xB3, 0x00, 0x00, 0x00,                           // 16a: call took
    0x48, 0x8D, 0x05, 0x16, 0x00, 0x00, 0x00,               // 16f: lea rax, [rip + .L8] ; 8: bit 32 too: a #GP
    0x49, 0x89, 0x85, 0xF0, 0x00, 0x00, 0x00,               // 176: mov qword [r13 + 0xF0], rax
    0xB9, 0x03, 0x01, 0x00, 0xC0,                           // 17d: mov ecx, 0xC0000103
    0x44, 0x89, 0xE0,                                       // 182: mov eax, r12d
    0xBA, 0x01, 0x00, 0x00, 0x00,                           // 185: mov edx, 1
    0x0F, 0x30,                                             // 18a: wrmsr
    0x49, 0x8D, 0xBD, 0x80, 0x00, 0x00, 0x00,               // 18c: .8: lea rdi, [r13 + 0x80]
    0xE8, 0x8A, 0x00, 0x00, 0x00,                           // 193: call took
    0x48, 0x8D, 0x05, 0x1C, 0x00, 0x00, 0x00,               // 198: lea rax, [rip + .L9] ; 9: RDMSR: as it was
    0x49, 0x89, 0x85, 0xF0, 0x00, 0x00, 0x00,               // 19f: mov qword [r13 + 0xF0], rax
    0xB9, 0x03, 0x01, 0x00, 0xC0,                           // 1a6: mov ecx, 0xC0000103
    0x0F, 0x32,                                             // 1ab: rdmsr
    0x48, 0xC1, 0xE2, 0x20,                                 // 1ad: shl rdx, 32
    0x48, 0x09, 0xD0,                                       // 1b1: or rax, rdx
    0x49, 0x89, 0x85, 0x88, 0x00, 0x00, 0x00,               // 1b4: mov qword [r13 + 0x88], rax
    0x49, 0x8D, 0xBD, 0x90, 0x00, 0x00, 0x00,               // 1bb: .9: lea rdi, [r13 + 0x90]
    0xE8, 0x5B, 0x00, 0x00, 0x00,                           // 1c2: call took
    0x49, 0xC7, 0x85, 0x80, 0x01, 0x00, 0x00, 0x00,         // 1c7: mov qword [r13 + 0x180], 0 ; 10: INVPCID: PCID 0,
    0x00, 0x00, 0x00,
    0x49, 0x8B, 0x85, 0x08, 0x01, 0x00, 0x00,               // 1d2: mov rax, qword [r13 + 0x108]
    0x49, 0x89, 0x85, 0x88, 0x01, 0x00, 0x00,               // 1d9: mov qword [r13 + 0x188], rax ; an address of its own,
    0x49, 0x8D, 0xB5, 0x80, 0x01, 0x00, 0x00,               // 1e0: lea rsi, [r13 + 0x180]
    0x31, 0xDB,                                             // 1e7: xor ebx, ebx ; types 0 to 3, and 4, no type
    0x49, 0x8D, 0xBD, 0x98, 0x00, 0x00, 0x00,               // 1e9: lea rdi, [r13 + 0x98]
    0x48, 0x8D, 0x05, 0x0C, 0x00, 0x00, 0x00,               // 1f0: .invpcid: lea rax, [rip + .Lnext]
    0x49, 0x89, 0x85, 0xF0, 0x00, 0x00, 0x00,               // 1f7: mov qword [r13 + 0xF0], rax
    0x66, 0x0F, 0x38, 0x82, 0x1E,                           // 1fe: invpcid rbx, xmmword [rsi]
    0xE8, 0x1A, 0x00, 0x00, 0x00,                           // 203: .next: call took
    0x48, 0x83, 0xC7, 0x08,                                 // 208: add rdi, 8
    0xFF, 0xC3,                                             // 20c: inc ebx
    0x83, 0xFB, 0x05,                                       // 20e: cmp ebx, 5
    0x72, 0xDD,                                             // 211: jb .Linvpcid
    0x41, 0xC7, 0x85, 0xC0, 0x00, 0x00, 0x00, 0x54,         // 213: mov dword [r13 + 0xC0], 0x58554154 ; 'TAUX'
    0x41, 0x55, 0x58,
    0xFA,                                                   // 21e: cli
    0xF4,                                                   // 21f: .dead: hlt
    0xEB, 0xFD,                                             // 220: jmp .Ldead
    0x49, 0x8B, 0x85, 0xF8, 0x00, 0x00, 0x00,               // 222: took: mov rax, qword [r13 + 0xF8] ; the step's fault, or 0
    0x48, 0x89, 0x07,                                       // 229: mov qword [rdi], rax
    0x49, 0xC7, 0x85, 0xF8, 0x00, 0x00, 0x00, 0x00,         // 22c: mov qword [r13 + 0xF8], 0
    0x00, 0x00, 0x00,
    0xC3,                                                   // 237: ret
    0x49, 0xC7, 0x85, 0xF8, 0x00, 0x00, 0x00, 0x06,         // 238: ud: mov qword [r13 + 0xF8], 6 ; a #UD: the step's fault,
    0x00, 0x00, 0x00,
    0xEB, 0x17,                                             // 243: jmp recover
    0x50,                                                   // 245: gp: push rax ; a #GP:
    0x8B, 0x44, 0x24, 0x08,                                 // 246: mov eax, dword [rsp + 8] ; its error code,
    0x48, 0xC1, 0xE0, 0x08,                                 // 24a: shl rax, 8 ; above the vector,
    0x0C, 0x0D,                                             // 24e: or al, 13
    0x49, 0x89, 0x85, 0xF8, 0x00, 0x00, 0x00,               // 250: mov qword [r13 + 0xF8], rax ; the step's fault
    0x58,                                                   // 257: pop rax
    0x48, 0x83, 0xC4, 0x08,                                 // 258: add rsp, 8 ; the error code
    0x50,                                                   // 25c: recover: push rax
    0x49, 0x8B, 0x85, 0xF0, 0x00, 0x00, 0x00,               // 25d: mov rax, qword [r13 + 0xF0] ; and on past the step
    0x48, 0x89, 0x44, 0x24, 0x08,                           // 264: mov qword [rsp + 8], rax
    0x58,                                                   // 269: pop rax
    0x48, 0xCF,                                             // 26a: iretq
    0x66, 0x89, 0x07,                                       // 26c: gate: mov word [rdi], ax ; a gate for rax
    0x66, 0xC7, 0x47, 0x02, 0x08, 0x00,                     // 26f: mov word [rdi + 2], 0x08
    0x66, 0xC7, 0x47, 0x04, 0x00, 0x8E,                     // 275: mov word [rdi + 4], 0x8E00
    0x48, 0xC1, 0xE8, 0x10,                                 // 27b: shr rax, 16
    0x66, 0x89, 0x47, 0x06,                                 // 27f: mov word [rdi + 6], ax
    0x48, 0xC1, 0xE8, 0x10,                                 // 283: shr rax, 16
    0x89, 0x47, 0x08,                                       // 287: mov dword [rdi + 8], eax
    0xC7, 0x47, 0x0C, 0x00, 0x00, 0x00, 0x00,               // 28a: mov dword [rdi + 12], 0
    0xC3,                                                   // 291: ret
    0xDF, 0x00,                                             // 292: idtr: dw 0xDF ; gates to 13
    0x00, 0xA0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,         // 294: dq 0xA000
];

/* What the guest leaves at `RESULTS`, a quadword a slot: each step's value
 * and the fault it took (`Fault`), 0 for none (`TA_*`); its mark at +0xC0;
 * what its CPUID offered at +0xC8, +0xD0 and +0xD8; and what the host gives
 * it at +0x100 and +0x108. */
const TA_SLOTS: usize = 24;
/// RDTSCP's TSC_AUX, RDPID's and RDMSR's as it starts, each with its fault.
const TA_FIRST_RDTSCP: usize = 0;
const TA_FIRST_RDPID: usize = 2;
const TA_FIRST_RDMSR: usize = 4;
/// Its write of its own value: the fault alone.
const TA_WRITE: usize = 6;
/// RDTSC, RDTSCP's TSC and its TSC_AUX, RDTSC, and the fault.
const TA_TSC_BEFORE: usize = 7;
const TA_RDTSCP_TSC: usize = 8;
const TA_RDTSCP_AUX: usize = 9;
const TA_TSC_AFTER: usize = 10;
const TA_RDTSCP_FAULT: usize = 11;
/// RDPID's and RDMSR's after it, each with its fault.
const TA_RDPID: usize = 12;
const TA_RDMSR: usize = 14;
/// The write with bit 32 -- the fault alone -- and RDMSR's after it.
const TA_BAD_WRITE: usize = 16;
const TA_AFTER_BAD: usize = 17;
/// INVPCID's five faults: types 0 to 3, and 4.
const TA_INVPCID: usize = 19;
const TA_INVPCID_TYPES: usize = 5;
const TA_DONE: u64 = RESULTS + 0xC0;
const TA_MARK: u32 = u32::from_le_bytes(*b"TAUX");
const TA_EXT1_EDX: u64 = RESULTS + 0xC8;
const TA_LEAF7_EBX: u64 = RESULTS + 0xD0;
const TA_LEAF7_ECX: u64 = RESULTS + 0xD8;
const TA_PATTERN: u64 = RESULTS + 0x100;
const TA_ADDRESS: u64 = RESULTS + 0x108;
/// What a step that did not fault leaves, and the two vectors one can: a
/// #GP's error code is above its vector (`FAULT_ERROR_SHIFT`), so 13 is a
/// #GP(0) and nothing else.
const NO_FAULT: u64 = 0;
const VECTOR_UD: u64 = 6;
const VECTOR_GP: u64 = 13;
const FAULT_ERROR_SHIFT: u32 = 8;
const FAULT_VECTOR: u64 = 0xFF;

/// A step's fault as the tscaux and spec guests leave it, said: none, a #UD,
/// a #GP(0), or the vector and error code of whatever else came in.
struct Fault(u64);

impl core::fmt::Display for Fault {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self.0 {
            NO_FAULT => f.write_str("none"),
            VECTOR_UD => f.write_str("#UD"),
            VECTOR_GP => f.write_str("#GP(0)"),
            v => write!(f, "vector {} with error code {:#x}", v & FAULT_VECTOR, v >> FAULT_ERROR_SHIFT),
        }
    }
}

/// Steps' faults, said one after the other.
fn faults(list: &[u64]) -> String {
    let mut said = String::new();
    for (i, &f) in list.iter().enumerate() {
        let _ = write!(said, "{}{}", if i == 0 { "" } else { ", " }, Fault(f));
    }
    said
}
/// CPUID's RDTSCP (0x8000_0001 EDX), INVPCID (leaf 7 EBX) and RDPID (ECX).
const EXT1_EDX_RDTSCP: u32 = 1 << 27;
const LEAF7_EBX_INVPCID: u32 = 1 << 10;
const LEAF7_ECX_RDPID: u32 = 1 << 22;
/// Its MSR exits: three RDMSRs and two WRMSRs of TSC_AUX.
const TA_RDMSRS: u64 = 3;
const TA_WRMSRS: u64 = 2;
/// The two VMs' values of TSC_AUX: 32 bits each, neither 0.
const TA_VMS: [u32; 2] = [0x5A5A_1001, 0xA5A5_2002];
const TSCAUX_BUDGET_MS: u64 = 10_000;

/// What one VM of the tscaux guest did: where it ran, what the run loop
/// counted, how it stopped, and what it left.
struct TscAuxRun {
    cpu: Option<u32>,
    us: u64,
    counts: Counts,
    stopped: Stopped,
    slots: [u64; TA_SLOTS],
    ext1_edx: u32,
    leaf7_ebx: u32,
    leaf7_ecx: u32,
    done: u32,
}

/// Run one VM of the tscaux guest, `pattern` its value of TSC_AUX, on the
/// CPU this runs on.
fn run_tscaux_vm(machine: &Arc<Machine>, pattern: u32) -> core::result::Result<TscAuxRun, String> {
    let made = |e: hvarch::Error| alloc::format!("could not be made: {}", e);
    let Some(doorbells) = Doorbells::new(1) else { return Err(String::from("out of memory")) };
    let (guest, mut cpus) = LinuxGuest::new(machine, MEMORY, false, 1, Arc::new(doorbells), false, false).map_err(made)?;
    let Some(bsp) = cpus.first_mut() else { return Err(String::from("no CPU")) };
    let m = guest.memory();
    one_cpu_board(m, &mut *bsp, TSCAUX_CODE)
        .and_then(|_| m.write_obj(TA_PATTERN, &u64::from(pattern)))
        .and_then(|_| m.write_obj(TA_ADDRESS, &ENTRY))
        .map_err(made)?;
    let start = time::boot_time_ns();
    let deadline = start.saturating_add(TSCAUX_BUDGET_MS * kcore::consts::NS_PER_MS);
    let counts = guest.run(&mut *bsp, machine, deadline, &Quiet);
    drop(cpus);
    let us = time::boot_time_ns().saturating_sub(start) / kcore::consts::NS_PER_US;
    let stopped = guest.take_stopped()
        .unwrap_or(Stopped { stop: GuestStop::Requested, cpu: 0, dump: String::new() });
    let cpu = guest.cpu_states().first().and_then(|&(_, h)| h);
    let unread = |e: hvarch::Error| alloc::format!("its results cannot be read: {}", e);
    let mut slots = [0u64; TA_SLOTS];
    for (i, slot) in slots.iter_mut().enumerate() {
        *slot = m.read_obj::<u64>(RESULTS + i as u64 * 8).map_err(unread)?;
    }
    let dword = |at: u64| m.read_obj::<u32>(at).map_err(unread);
    Ok(TscAuxRun {
        cpu,
        us,
        counts,
        stopped,
        slots,
        ext1_edx: dword(TA_EXT1_EDX)?,
        leaf7_ebx: dword(TA_LEAF7_EBX)?,
        leaf7_ecx: dword(TA_LEAF7_ECX)?,
        done: dword(TA_DONE)?,
    })
}

/// Run the tscaux guest: two VMs of one CPU each, one after the other on
/// the CPU this runs on, through the run loop a Linux guest's go through.
#[inline(never)]
fn run_tscaux(machine: &Arc<Machine>, out: &mut dyn Write) -> bool {
    let _ = writeln!(out, "hv: guest {} -- {}", TSCAUX_NAME, TSCAUX_ABOUT);
    let mut runs = alloc::vec::Vec::new();
    for &pattern in TA_VMS.iter() {
        match run_tscaux_vm(machine, pattern) {
            Ok(run) => {
                if let GuestStop::Refused(Refusal::NotOn(cpu)) = run.stopped.stop {
                    let _ = writeln!(out, "hv: guest {} not run -- the extension is not on for cpu {}: hv on first",
                                     TSCAUX_NAME, cpu);
                    return false;
                }
                runs.push(run);
            }
            Err(why) => {
                let _ = writeln!(out, "hv: guest {} FAILED -- {}", TSCAUX_NAME, why);
                return false;
            }
        }
    }
    let [a, b] = runs.as_slice() else {
        let _ = writeln!(out, "hv: guest {} FAILED -- {} VMs run, not two", TSCAUX_NAME, runs.len());
        return false;
    };
    let on = |c: Option<u32>| c.map_or(String::from("no cpu"), |c| alloc::format!("cpu {}", c));
    let _ = writeln!(out, "  ran on     {}, {} us -- vm A; vm B on {}, {} us", on(a.cpu), a.us, on(b.cpu), b.us);
    let _ = writeln!(out, "  exits      {} and {}: {} and {} rdmsr, {} and {} wrmsr, {} and {} refused, {} and {} #UDs \
                           given",
                     a.counts.exits, b.counts.exits, a.counts.msr_read, b.counts.msr_read, a.counts.msr_write,
                     b.counts.msr_write, a.counts.msr_gp, b.counts.msr_gp, a.counts.ud, b.counts.ud);
    let (mut says_a, mut says_b) = (String::new(), String::new());
    let _ = describe_stop(&a.stopped.stop, 1, TSCAUX_BUDGET_MS, &mut says_a);
    let _ = describe_stop(&b.stopped.stop, 1, TSCAUX_BUDGET_MS, &mut says_b);
    let _ = writeln!(out, "  stopped    vm A {}; vm B {}", says_a, says_b);

    match check_tscaux(a, b) {
        Ok(checked) => {
            let _ = writeln!(out, "  checked    {}", checked);
            let _ = writeln!(out, "hv: guest {} ok", TSCAUX_NAME);
            true
        }
        Err(why) => {
            let _ = writeln!(out, "hv: guest {} FAILED -- {}", TSCAUX_NAME, why);
            for (name, run) in [("A", a), ("B", b)] {
                let _ = writeln!(out, "  vm {}'s results {:x?}", name, run.slots);
                let _ = writeln!(out, "  vm {}'s cpu {} as it stopped:", name, run.stopped.cpu);
                let _ = out.write_str(&run.stopped.dump);
            }
            false
        }
    }
}

/// A step's value and fault, held to what was wanted: the value where it
/// was not to fault, the vector where it was.
fn tscaux_step(run: &TscAuxRun, at: usize, fault: u64, want: u64, what: &str) -> core::result::Result<(), String> {
    let (value, got) = (run.slots[at], run.slots[at + 1]);
    if got != fault || (fault == NO_FAULT && value != want) {
        return Err(if fault == NO_FAULT {
            alloc::format!("{} read {:#x} with fault {}: wanted {:#x}", what, value, Fault(got), want)
        } else {
            alloc::format!("{} faulted with {}: wanted {}", what, Fault(got), Fault(fault))
        });
    }
    Ok(())
}

/// Both VMs ran on one CPU -- where the first's TSC_AUX would be the
/// second's to read, were the CPU's the guests' -- each to its halt; each
/// was told RDTSCP, RDPID and INVPCID exactly where they run in a guest
/// (`hvarch::x86::offers`), and found each instruction so: run where it was
/// told, a #UD where not; each read TSC_AUX as 0 as it started, the second
/// where the first had left its own, read back the value it wrote by each
/// instruction it has and by RDMSR -- RDTSCP's TSC between two RDTSCs -- and
/// had the write of bit 32 refused, its value still there; RDMSR and WRMSR
/// of TSC_AUX a #GP where it has neither instruction; INVPCID's four types
/// run and a fifth a #GP where it has it; and the run loop saw every RDMSR
/// and WRMSR, and no RDTSCP where it is offered.
fn check_tscaux(a: &TscAuxRun, b: &TscAuxRun) -> core::result::Result<String, String> {
    let runs = hvarch::x86::offers();
    let tsc_aux = runs.rdtscp || runs.rdpid;
    let fault = |has: bool, otherwise: u64| if has { NO_FAULT } else { otherwise };
    if a.cpu.is_none() || a.cpu != b.cpu {
        return Err(alloc::format!("the VMs ran on {:?} and {:?}: not one CPU, where the first's TSC_AUX would be \
                                   the second's", a.cpu, b.cpu));
    }
    let vms = [("A", a, TA_VMS[0]), ("B", b, TA_VMS[1])];
    for (name, run, _) in vms {
        if !matches!(run.stopped.stop, GuestStop::Halted { .. }) || run.done != TA_MARK {
            return Err(alloc::format!("vm {} did not run to its halt: its mark is {:#x}", name, run.done));
        }
    }
    for (name, run, _) in vms {
        let told = [run.ext1_edx & EXT1_EDX_RDTSCP != 0, run.leaf7_ecx & LEAF7_ECX_RDPID != 0,
                    run.leaf7_ebx & LEAF7_EBX_INVPCID != 0];
        if told != [runs.rdtscp, runs.rdpid, runs.invpcid] {
            return Err(alloc::format!("vm {}'s CPUID offered RDTSCP, RDPID and INVPCID {:?}: wanted {:?}, what runs \
                                       in a guest here", name, told, [runs.rdtscp, runs.rdpid, runs.invpcid]));
        }
    }
    /* What each was to see first -- 0 where the other had left its own --
     * before the rest. */
    for (name, run, _) in vms {
        tscaux_step(run, TA_FIRST_RDTSCP, fault(runs.rdtscp, VECTOR_UD), 0,
                    &alloc::format!("vm {}'s RDTSCP as it started", name))?;
        tscaux_step(run, TA_FIRST_RDPID, fault(runs.rdpid, VECTOR_UD), 0,
                    &alloc::format!("vm {}'s RDPID as it started", name))?;
        tscaux_step(run, TA_FIRST_RDMSR, fault(tsc_aux, VECTOR_GP), 0,
                    &alloc::format!("vm {}'s RDMSR of TSC_AUX as it started", name))?;
    }
    for (name, run, pattern) in vms {
        let pattern = u64::from(pattern);
        if run.slots[TA_WRITE] != fault(tsc_aux, VECTOR_GP) {
            return Err(alloc::format!("vm {}'s write of TSC_AUX faulted with {}: wanted {}", name,
                                      Fault(run.slots[TA_WRITE]), Fault(fault(tsc_aux, VECTOR_GP))));
        }
        let want = fault(runs.rdtscp, VECTOR_UD);
        let (before, at, after) = (run.slots[TA_TSC_BEFORE], run.slots[TA_RDTSCP_TSC], run.slots[TA_TSC_AFTER]);
        if run.slots[TA_RDTSCP_FAULT] != want
            || (want == NO_FAULT && (run.slots[TA_RDTSCP_AUX] != pattern || before > at || at > after))
        {
            return Err(alloc::format!("vm {}'s RDTSCP read TSC_AUX {:#x} and the TSC {:#x} between {:#x} and {:#x}, \
                                       faulting with {}: wanted {:#x}, in order, and fault {}", name,
                                      run.slots[TA_RDTSCP_AUX], at, before, after,
                                      Fault(run.slots[TA_RDTSCP_FAULT]), pattern, Fault(want)));
        }
        tscaux_step(run, TA_RDPID, fault(runs.rdpid, VECTOR_UD), pattern,
                    &alloc::format!("vm {}'s RDPID after its write", name))?;
        tscaux_step(run, TA_RDMSR, fault(tsc_aux, VECTOR_GP), pattern,
                    &alloc::format!("vm {}'s RDMSR after its write", name))?;
        if run.slots[TA_BAD_WRITE] != VECTOR_GP {
            return Err(alloc::format!("vm {}'s write of TSC_AUX with bit 32 faulted with {}: wanted a #GP(0)",
                                      name, Fault(run.slots[TA_BAD_WRITE])));
        }
        tscaux_step(run, TA_AFTER_BAD, fault(tsc_aux, VECTOR_GP), pattern,
                    &alloc::format!("vm {}'s RDMSR after the write refused", name))?;
    }
    for (name, run, _) in vms {
        let types = &run.slots[TA_INVPCID..TA_INVPCID + TA_INVPCID_TYPES];
        let want = if runs.invpcid {
            [NO_FAULT, NO_FAULT, NO_FAULT, NO_FAULT, VECTOR_GP]
        } else {
            [VECTOR_UD; TA_INVPCID_TYPES]
        };
        if types != want {
            return Err(alloc::format!("vm {}'s INVPCID of types 0 to 4 faulted with {}: wanted {}", name,
                                      faults(types), faults(&want)));
        }
    }
    for (name, run, _) in vms {
        let c = &run.counts;
        let refused = if tsc_aux { 1 } else { TA_RDMSRS + TA_WRMSRS };
        if c.msr_read != TA_RDMSRS || c.msr_write != TA_WRMSRS || c.msr_gp != refused
            || (runs.rdtscp && c.ud != 0)
        {
            return Err(alloc::format!("vm {}'s run loop saw {} RDMSRs and {} WRMSRs, refused {} and gave {} #UDs: \
                                       wanted {}, {}, {} and none for RDTSCP where it runs", name, c.msr_read,
                                      c.msr_write, c.msr_gp, c.ud, TA_RDMSRS, TA_WRMSRS, refused));
        }
    }
    let yes = |b: bool| if b { "yes" } else { "no" };
    let host = host_has();
    Ok(alloc::format!("RDTSCP {}, RDPID {}, INVPCID {}, as its CPUID said -- the CPU's own CPUID {} RDPID and {} \
                       INVPCID; vm B read TSC_AUX as 0 where vm A had left its own, each read back the value it wrote \
                       -- bit 32 refused -- and INVPCID {}",
                      yes(runs.rdtscp), yes(runs.rdpid), yes(runs.invpcid), has(host.rdpid), has(host.invpcid),
                      if runs.invpcid { "ran types 0 to 3, 4 a #GP" } else { "was a #UD" }))
}

/* ---- spec: a guest's speculation controls its own ---- */

const SPEC_NAME: &str = "spec";
const SPEC_ABOUT: &str = "two VMs on one CPU, one after the other: each reads what its CPUID offers of the speculation \
                          controls, reads IA32_SPEC_CTRL as it starts, writes every control offered into it and reads \
                          it back, has bit 62 refused, asks for three IBPBs by IA32_PRED_CMD, and has a read of that \
                          and its bit 1 refused -- SPEC_CTRL its own, made the CPU's over the host's for its run and \
                          the host's alone again after, and each IBPB done before its next entry";

/* A Linux guest's CPU, one, in long mode with an IDT of its own, whose #UD
 * and #GP handlers note the vector -- a #GP's error code above it -- and go
 * on past the step that faulted, the address each step leaves at +0xF0, as
 * the tscaux guest's do. It reads
 * leaf 7's last subleaf and EDX, subleaf 2's EDX, 0x8000_0008's EBX and
 * 0x8000_0021's EAX; then IA32_SPEC_CTRL; writes the host's word at +0x100
 * into it -- every control its CPUID offers -- and reads it back; writes it
 * with bit 62 set as well and reads it again; writes IA32_PRED_CMD's IBPB
 * three times, reads PRED_CMD, and writes its bit 1; leaves its mark and
 * halts. Each step's value, and the vector it faulted with (`Fault`) or 0, a
 * quadword each from `RESULTS` on. Assembled from this source with clang, the
 * offsets in the comments its listing's. */
const SPEC_CODE: &[u8] = &[
    0x48, 0x8D, 0x05, 0xDC, 0x01, 0x00, 0x00,               // 00: start: lea rax, [rip + ud] ; gate 6, #UD
    0xBF, 0x60, 0xA0, 0x00, 0x00,                           // 07: mov edi, 0xA060
    0xE8, 0x06, 0x02, 0x00, 0x00,                           // 0c: call gate
    0x48, 0x8D, 0x05, 0xD8, 0x01, 0x00, 0x00,               // 11: lea rax, [rip + gp] ; gate 13, #GP
    0xBF, 0xD0, 0xA0, 0x00, 0x00,                           // 18: mov edi, 0xA0D0
    0xE8, 0xF5, 0x01, 0x00, 0x00,                           // 1d: call gate
    0x0F, 0x01, 0x1D, 0x14, 0x02, 0x00, 0x00,               // 22: lidt [rip + idtr]
    0x41, 0xBD, 0x00, 0x70, 0x00, 0x00,                     // 29: mov r13d, 0x7000 ; its results
    0x4D, 0x8B, 0xA5, 0x00, 0x01, 0x00, 0x00,               // 2f: mov r12, qword [r13 + 0x100] ; its SPEC_CTRL
    0xB8, 0x07, 0x00, 0x00, 0x00,                           // 36: mov eax, 7 ; what its CPUID offers
    0x31, 0xC9,                                             // 3b: xor ecx, ecx
    0x0F, 0xA2,                                             // 3d: cpuid
    0x41, 0x89, 0x85, 0xC8, 0x00, 0x00, 0x00,               // 3f: mov dword [r13 + 0xC8], eax ; leaf 7's last subleaf
    0x41, 0x89, 0x95, 0xCC, 0x00, 0x00, 0x00,               // 46: mov dword [r13 + 0xCC], edx ; IBRS and IBPB, STIBP, SSBD
    0xB8, 0x07, 0x00, 0x00, 0x00,                           // 4d: mov eax, 7
    0xB9, 0x02, 0x00, 0x00, 0x00,                           // 52: mov ecx, 2
    0x0F, 0xA2,                                             // 57: cpuid
    0x41, 0x89, 0x95, 0xD0, 0x00, 0x00, 0x00,               // 59: mov dword [r13 + 0xD0], edx ; PSFD, IPRED, RRSBA, DDPD_U, BHI
    0xB8, 0x08, 0x00, 0x00, 0x80,                           // 60: mov eax, 0x80000008
    0x31, 0xC9,                                             // 65: xor ecx, ecx
    0x0F, 0xA2,                                             // 67: cpuid
    0x41, 0x89, 0x9D, 0xD4, 0x00, 0x00, 0x00,               // 69: mov dword [r13 + 0xD4], ebx ; AMD's IBPB, IBRS, STIBP, SSBD, PSFD
    0xB8, 0x21, 0x00, 0x00, 0x80,                           // 70: mov eax, 0x80000021
    0x31, 0xC9,                                             // 75: xor ecx, ecx
    0x0F, 0xA2,                                             // 77: cpuid
    0x41, 0x89, 0x85, 0xD8, 0x00, 0x00, 0x00,               // 79: mov dword [r13 + 0xD8], eax ; SBPB
    0x48, 0x8D, 0x05, 0x19, 0x00, 0x00, 0x00,               // 80: lea rax, [rip + .L1] ; 1: SPEC_CTRL as it starts
    0x49, 0x89, 0x85, 0xF0, 0x00, 0x00, 0x00,               // 87: mov qword [r13 + 0xF0], rax
    0xB9, 0x48, 0x00, 0x00, 0x00,                           // 8e: mov ecx, 0x48
    0x0F, 0x32,                                             // 93: rdmsr
    0x48, 0xC1, 0xE2, 0x20,                                 // 95: shl rdx, 32
    0x48, 0x09, 0xD0,                                       // 99: or rax, rdx
    0x49, 0x89, 0x45, 0x00,                                 // 9c: mov qword [r13 + 0x00], rax
    0x49, 0x8D, 0x7D, 0x08,                                 // a0: .1: lea rdi, [r13 + 0x08]
    0xE8, 0x24, 0x01, 0x00, 0x00,                           // a4: call took
    0x48, 0x8D, 0x05, 0x18, 0x00, 0x00, 0x00,               // a9: lea rax, [rip + .L2] ; 2: its own into it
    0x49, 0x89, 0x85, 0xF0, 0x00, 0x00, 0x00,               // b0: mov qword [r13 + 0xF0], rax
    0xB9, 0x48, 0x00, 0x00, 0x00,                           // b7: mov ecx, 0x48
    0x44, 0x89, 0xE0,                                       // bc: mov eax, r12d
    0x4C, 0x89, 0xE2,                                       // bf: mov rdx, r12
    0x48, 0xC1, 0xEA, 0x20,                                 // c2: shr rdx, 32
    0x0F, 0x30,                                             // c6: wrmsr
    0x49, 0x8D, 0x7D, 0x10,                                 // c8: .2: lea rdi, [r13 + 0x10]
    0xE8, 0xFC, 0x00, 0x00, 0x00,                           // cc: call took
    0x48, 0x8D, 0x05, 0x19, 0x00, 0x00, 0x00,               // d1: lea rax, [rip + .L3] ; 3: and back
    0x49, 0x89, 0x85, 0xF0, 0x00, 0x00, 0x00,               // d8: mov qword [r13 + 0xF0], rax
    0xB9, 0x48, 0x00, 0x00, 0x00,                           // df: mov ecx, 0x48
    0x0F, 0x32,                                             // e4: rdmsr
    0x48, 0xC1, 0xE2, 0x20,                                 // e6: shl rdx, 32
    0x48, 0x09, 0xD0,                                       // ea: or rax, rdx
    0x49, 0x89, 0x45, 0x18,                                 // ed: mov qword [r13 + 0x18], rax
    0x49, 0x8D, 0x7D, 0x20,                                 // f1: .3: lea rdi, [r13 + 0x20]
    0xE8, 0xD3, 0x00, 0x00, 0x00,                           // f5: call took
    0x48, 0x8D, 0x05, 0x16, 0x00, 0x00, 0x00,               // fa: lea rax, [rip + .L4] ; 4: bit 62 too: a #GP
    0x49, 0x89, 0x85, 0xF0, 0x00, 0x00, 0x00,               // 101: mov qword [r13 + 0xF0], rax
    0xB9, 0x48, 0x00, 0x00, 0x00,                           // 108: mov ecx, 0x48
    0x44, 0x89, 0xE0,                                       // 10d: mov eax, r12d
    0xBA, 0x00, 0x00, 0x00, 0x40,                           // 110: mov edx, 0x40000000
    0x0F, 0x30,                                             // 115: wrmsr
    0x49, 0x8D, 0x7D, 0x28,                                 // 117: .4: lea rdi, [r13 + 0x28]
    0xE8, 0xAD, 0x00, 0x00, 0x00,                           // 11b: call took
    0x48, 0x8D, 0x05, 0x19, 0x00, 0x00, 0x00,               // 120: lea rax, [rip + .L5] ; 5: as it was
    0x49, 0x89, 0x85, 0xF0, 0x00, 0x00, 0x00,               // 127: mov qword [r13 + 0xF0], rax
    0xB9, 0x48, 0x00, 0x00, 0x00,                           // 12e: mov ecx, 0x48
    0x0F, 0x32,                                             // 133: rdmsr
    0x48, 0xC1, 0xE2, 0x20,                                 // 135: shl rdx, 32
    0x48, 0x09, 0xD0,                                       // 139: or rax, rdx
    0x49, 0x89, 0x45, 0x30,                                 // 13c: mov qword [r13 + 0x30], rax
    0x49, 0x8D, 0x7D, 0x38,                                 // 140: .5: lea rdi, [r13 + 0x38]
    0xE8, 0x84, 0x00, 0x00, 0x00,                           // 144: call took
    0x31, 0xDB,                                             // 149: xor ebx, ebx ; 6: three IBPBs
    0x49, 0x8D, 0x7D, 0x40,                                 // 14b: lea rdi, [r13 + 0x40]
    0x48, 0x8D, 0x05, 0x15, 0x00, 0x00, 0x00,               // 14f: .ibpb: lea rax, [rip + .Lasked]
    0x49, 0x89, 0x85, 0xF0, 0x00, 0x00, 0x00,               // 156: mov qword [r13 + 0xF0], rax
    0xB9, 0x49, 0x00, 0x00, 0x00,                           // 15d: mov ecx, 0x49
    0xB8, 0x01, 0x00, 0x00, 0x00,                           // 162: mov eax, 1
    0x31, 0xD2,                                             // 167: xor edx, edx
    0x0F, 0x30,                                             // 169: wrmsr
    0xE8, 0x5D, 0x00, 0x00, 0x00,                           // 16b: .asked: call took
    0x48, 0x83, 0xC7, 0x08,                                 // 170: add rdi, 8
    0xFF, 0xC3,                                             // 174: inc ebx
    0x83, 0xFB, 0x03,                                       // 176: cmp ebx, 3
    0x72, 0xD4,                                             // 179: jb .Libpb
    0x48, 0x8D, 0x05, 0x0E, 0x00, 0x00, 0x00,               // 17b: lea rax, [rip + .L7] ; 7: PRED_CMD read: a #GP
    0x49, 0x89, 0x85, 0xF0, 0x00, 0x00, 0x00,               // 182: mov qword [r13 + 0xF0], rax
    0xB9, 0x49, 0x00, 0x00, 0x00,                           // 189: mov ecx, 0x49
    0x0F, 0x32,                                             // 18e: rdmsr
    0x49, 0x8D, 0x7D, 0x58,                                 // 190: .7: lea rdi, [r13 + 0x58]
    0xE8, 0x34, 0x00, 0x00, 0x00,                           // 194: call took
    0x48, 0x8D, 0x05, 0x15, 0x00, 0x00, 0x00,               // 199: lea rax, [rip + .L8] ; 8: its bit 1: a #GP
    0x49, 0x89, 0x85, 0xF0, 0x00, 0x00, 0x00,               // 1a0: mov qword [r13 + 0xF0], rax
    0xB9, 0x49, 0x00, 0x00, 0x00,                           // 1a7: mov ecx, 0x49
    0xB8, 0x02, 0x00, 0x00, 0x00,                           // 1ac: mov eax, 2
    0x31, 0xD2,                                             // 1b1: xor edx, edx
    0x0F, 0x30,                                             // 1b3: wrmsr
    0x49, 0x8D, 0x7D, 0x60,                                 // 1b5: .8: lea rdi, [r13 + 0x60]
    0xE8, 0x0F, 0x00, 0x00, 0x00,                           // 1b9: call took
    0x41, 0xC7, 0x85, 0xC0, 0x00, 0x00, 0x00, 0x53,         // 1be: mov dword [r13 + 0xC0], 0x43455053 ; 'SPEC'
    0x50, 0x45, 0x43,
    0xFA,                                                   // 1c9: cli
    0xF4,                                                   // 1ca: .dead: hlt
    0xEB, 0xFD,                                             // 1cb: jmp .Ldead
    0x49, 0x8B, 0x85, 0xF8, 0x00, 0x00, 0x00,               // 1cd: took: mov rax, qword [r13 + 0xF8] ; the step's fault, or 0
    0x48, 0x89, 0x07,                                       // 1d4: mov qword [rdi], rax
    0x49, 0xC7, 0x85, 0xF8, 0x00, 0x00, 0x00, 0x00,         // 1d7: mov qword [r13 + 0xF8], 0
    0x00, 0x00, 0x00,
    0xC3,                                                   // 1e2: ret
    0x49, 0xC7, 0x85, 0xF8, 0x00, 0x00, 0x00, 0x06,         // 1e3: ud: mov qword [r13 + 0xF8], 6 ; a #UD: the step's fault,
    0x00, 0x00, 0x00,
    0xEB, 0x17,                                             // 1ee: jmp recover
    0x50,                                                   // 1f0: gp: push rax ; a #GP:
    0x8B, 0x44, 0x24, 0x08,                                 // 1f1: mov eax, dword [rsp + 8] ; its error code,
    0x48, 0xC1, 0xE0, 0x08,                                 // 1f5: shl rax, 8 ; above the vector,
    0x0C, 0x0D,                                             // 1f9: or al, 13
    0x49, 0x89, 0x85, 0xF8, 0x00, 0x00, 0x00,               // 1fb: mov qword [r13 + 0xF8], rax ; the step's fault
    0x58,                                                   // 202: pop rax
    0x48, 0x83, 0xC4, 0x08,                                 // 203: add rsp, 8 ; the error code
    0x50,                                                   // 207: recover: push rax
    0x49, 0x8B, 0x85, 0xF0, 0x00, 0x00, 0x00,               // 208: mov rax, qword [r13 + 0xF0] ; and on past the step
    0x48, 0x89, 0x44, 0x24, 0x08,                           // 20f: mov qword [rsp + 8], rax
    0x58,                                                   // 214: pop rax
    0x48, 0xCF,                                             // 215: iretq
    0x66, 0x89, 0x07,                                       // 217: gate: mov word [rdi], ax ; a gate for rax
    0x66, 0xC7, 0x47, 0x02, 0x08, 0x00,                     // 21a: mov word [rdi + 2], 0x08
    0x66, 0xC7, 0x47, 0x04, 0x00, 0x8E,                     // 220: mov word [rdi + 4], 0x8E00
    0x48, 0xC1, 0xE8, 0x10,                                 // 226: shr rax, 16
    0x66, 0x89, 0x47, 0x06,                                 // 22a: mov word [rdi + 6], ax
    0x48, 0xC1, 0xE8, 0x10,                                 // 22e: shr rax, 16
    0x89, 0x47, 0x08,                                       // 232: mov dword [rdi + 8], eax
    0xC7, 0x47, 0x0C, 0x00, 0x00, 0x00, 0x00,               // 235: mov dword [rdi + 12], 0
    0xC3,                                                   // 23c: ret
    0xDF, 0x00,                                             // 23d: idtr: dw 0xDF ; gates to 13
    0x00, 0xA0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,         // 23f: dq 0xA000
];

/* What the guest leaves at `RESULTS`, a quadword a slot: each step's value
 * and the fault it took (`Fault`), 0 for none (`SG_*`); its mark at +0xC0;
 * what its CPUID offered at +0xC8 on; and what the host gives it, at +0x100. */
const SG_SLOTS: usize = 13;
/// SPEC_CTRL as it starts, with its fault; the fault of its write; SPEC_CTRL
/// read back, with its fault; the fault of the write with bit 62; SPEC_CTRL
/// read again, with its fault.
const SG_FIRST: usize = 0;
const SG_WRITE: usize = 2;
const SG_BACK: usize = 3;
const SG_BAD_WRITE: usize = 5;
const SG_AFTER_BAD: usize = 6;
/// The faults of its three IBPBs, of its read of PRED_CMD, and of PRED_CMD's
/// bit 1.
const SG_IBPBS: usize = 8;
const SG_IBPBS_ASKED: u64 = 3;
const SG_PRED_READ: usize = 11;
const SG_PRED_BAD: usize = 12;
const SG_DONE: u64 = RESULTS + 0xC0;
const SG_MARK: u32 = u32::from_le_bytes(*b"SPEC");
const SG_LEAF7_EAX: u64 = RESULTS + 0xC8;
const SG_LEAF7_EDX: u64 = RESULTS + 0xCC;
const SG_LEAF7_2_EDX: u64 = RESULTS + 0xD0;
const SG_EXT8_EBX: u64 = RESULTS + 0xD4;
const SG_EXT21_EAX: u64 = RESULTS + 0xD8;
const SG_WORD: u64 = RESULTS + 0x100;
/// What it writes where no control of IA32_SPEC_CTRL is offered: IBRS, a #GP
/// there.
const SG_NONE_OFFERED: u64 = 1;
/// IA32_PRED_CMD's IBPB, what its three writes ask for.
const SG_PRED_IBPB: u64 = 1;
/// Its MSR exits: SPEC_CTRL read three times and written twice, PRED_CMD
/// written four times and read once.
const SG_RDMSRS: u64 = 4;
const SG_WRMSRS: u64 = 6;
/// Its accesses of SPEC_CTRL, and those of PRED_CMD always refused: its
/// read and its bit 1.
const SG_SPEC_ACCESSES: u64 = 5;
const SG_PRED_REFUSED: u64 = 2;
const SPEC_BUDGET_MS: u64 = 10_000;

/// What the guest's CPUID promised it of IA32_SPEC_CTRL and IA32_PRED_CMD,
/// from the manuals: each control's bits, Intel's leaves and AMD's.
/// What the host CPU's own CPUID says it has, read here and nowhere else in
/// the hypervisor -- not through the functions (`fp::offered`,
/// `spec::guest_controls`, `x86::offers`) that decide what a guest is
/// offered, what its check expects and what `hv info` says, which agreeing
/// among themselves held nothing to the CPU: a withheld feature's branch
/// passed saying the CPU had none.
struct HostHas {
    pku: bool,
    rdpid: bool,
    invpcid: bool,
    controls: hvarch::x86::spec::Controls,
}

fn host_has() -> HostHas {
    use hvarch::x86::cpu::cpuid_count;
    let (l7_eax, l7_ebx, l7_ecx, l7_edx) = cpuid_count(7, 0).map_or((0, 0, 0, 0), |c| (c.eax, c.ebx, c.ecx, c.edx));
    let l72_edx = if l7_eax >= 2 { cpuid_count(7, 2).map_or(0, |c| c.edx) } else { 0 };
    let e8_ebx = cpuid_count(0x8000_0008, 0).map_or(0, |c| c.ebx);
    let e21_eax = cpuid_count(0x8000_0021, 0).map_or(0, |c| c.eax);
    HostHas {
        pku: l7_ecx & (1 << 3) != 0,
        rdpid: l7_ecx & (1 << 22) != 0,
        invpcid: l7_ebx & (1 << 10) != 0,
        controls: sg_promised(l7_edx, l72_edx, e8_ebx, e21_eax),
    }
}

/// "has" or "has no", for a sentence about what the CPU has.
fn has(yes: bool) -> &'static str {
    if yes { "has" } else { "has no" }
}

fn sg_promised(l7_edx: u32, l72_edx: u32, e8_ebx: u32, e21_eax: u32) -> hvarch::x86::spec::Controls {
    let bit = |word: u32, b: u32| word & (1 << b) != 0;
    let has = |yes: bool, v: u64| if yes { v } else { 0 };
    hvarch::x86::spec::Controls {
        spec_ctrl: has(bit(l7_edx, 26) || bit(e8_ebx, 14), 1 << 0)   // IBRS
            | has(bit(l7_edx, 27) || bit(e8_ebx, 15), 1 << 1)          // STIBP
            | has(bit(l7_edx, 31) || bit(e8_ebx, 24), 1 << 2)          // SSBD
            | has(bit(l72_edx, 0) || bit(e8_ebx, 28), 1 << 7)          // PSFD
            | has(bit(l72_edx, 1), 3 << 3)                             // IPRED_DIS
            | has(bit(l72_edx, 2), 3 << 5)                             // RRSBA_DIS
            | has(bit(l72_edx, 3), 1 << 8)                             // DDPD_U
            | has(bit(l72_edx, 4), 1 << 10),                           // BHI_DIS_S
        pred_cmd: has(bit(l7_edx, 26) || bit(e8_ebx, 12), 1 << 0)    // IBPB
            | has(bit(e21_eax, 27), 1 << 7),                           // SBPB
    }
}

/// What one VM of the spec guest did: where it ran, what the run loop
/// counted, how it stopped, what it left, and what its backend kept.
struct SpecRun {
    cpu: Option<u32>,
    us: u64,
    counts: Counts,
    stopped: Stopped,
    slots: [u64; SG_SLOTS],
    told: hvarch::x86::spec::Controls,
    done: u32,
    /// The IBPBs it asked for and those answered; the IA32_SPEC_CTRL its
    /// last entry ran under; and, after its run, the CPU's -- whether it is
    /// the host's (`spec::held`).
    asked: u64,
    answered: u64,
    ran_with: Option<u64>,
    held: Option<bool>,
}

/// Run one VM of the spec guest, `word` what it writes into IA32_SPEC_CTRL,
/// on the CPU this runs on.
fn run_spec_vm(machine: &Arc<Machine>, word: u64) -> core::result::Result<SpecRun, String> {
    let made = |e: hvarch::Error| alloc::format!("could not be made: {}", e);
    let Some(doorbells) = Doorbells::new(1) else { return Err(String::from("out of memory")) };
    let (guest, mut cpus) = LinuxGuest::new(machine, MEMORY, false, 1, Arc::new(doorbells), false, false).map_err(made)?;
    let Some(bsp) = cpus.first_mut() else { return Err(String::from("no CPU")) };
    let m = guest.memory();
    one_cpu_board(m, &mut *bsp, SPEC_CODE).and_then(|_| m.write_obj(SG_WORD, &word)).map_err(made)?;
    /* What its entries ran under read off the CPU, not what was meant */
    match bsp.backend_mut() {
        Backend::Svm(v) => v.msrs_mut().measure(),
        Backend::Vmx(v) => v.msrs_mut().measure(),
    }
    let start = time::boot_time_ns();
    let deadline = start.saturating_add(SPEC_BUDGET_MS * kcore::consts::NS_PER_MS);
    let counts = guest.run(&mut *bsp, machine, deadline, &Quiet);
    /* Asked here, on the CPU it ran on, after its last exit -- held to be
     * that CPU below. */
    let here = kcore::cpu::id();
    let held = hvarch::x86::spec::held();
    let (asked, answered, ran_with) = match &*bsp.backend_mut() {
        Backend::Svm(v) => (v.msrs().ibpbs(), v.msrs().answered(), v.msrs().ran_with()),
        Backend::Vmx(v) => (v.msrs().ibpbs(), v.msrs().answered(), v.msrs().ran_with()),
    };
    drop(cpus);
    let us = time::boot_time_ns().saturating_sub(start) / kcore::consts::NS_PER_US;
    let stopped = guest.take_stopped()
        .unwrap_or(Stopped { stop: GuestStop::Requested, cpu: 0, dump: String::new() });
    let cpu = guest.cpu_states().first().and_then(|&(_, h)| h);
    if let Some(ran) = cpu.filter(|&c| c != here) {
        return Err(alloc::format!("it ran on cpu {}, and IA32_SPEC_CTRL was read back on cpu {}", ran, here));
    }
    let unread = |e: hvarch::Error| alloc::format!("its results cannot be read: {}", e);
    let mut slots = [0u64; SG_SLOTS];
    for (i, slot) in slots.iter_mut().enumerate() {
        *slot = m.read_obj::<u64>(RESULTS + i as u64 * 8).map_err(unread)?;
    }
    let dword = |at: u64| m.read_obj::<u32>(at).map_err(unread);
    let told = sg_promised(dword(SG_LEAF7_EDX)?, dword(SG_LEAF7_2_EDX)?, dword(SG_EXT8_EBX)?, dword(SG_EXT21_EAX)?);
    /* Subleaf 2 is read by a kernel only where leaf 7's EAX says it is
     * there: controls it offers past that are offered to nobody. */
    let (last, sub2) = (dword(SG_LEAF7_EAX)?, dword(SG_LEAF7_2_EDX)?);
    if sub2 != 0 && last < 2 {
        return Err(alloc::format!("leaf 7.2 EDX offers {:#x}, and leaf 7's EAX says its last subleaf is {}", sub2,
                                  last));
    }
    Ok(SpecRun { cpu, us, counts, stopped, slots, told, done: dword(SG_DONE)?, asked, answered, ran_with, held })
}

/// Run the spec guest: two VMs of one CPU each, one after the other on the
/// CPU this runs on, through the run loop a Linux guest's go through.
#[inline(never)]
fn run_spec_guest(machine: &Arc<Machine>, out: &mut dyn Write) -> bool {
    let _ = writeln!(out, "hv: guest {} -- {}", SPEC_NAME, SPEC_ABOUT);
    let controls = hvarch::x86::spec::guest_controls();
    /* Every control for vm A, the lowest one alone for vm B: B under A's
     * bits shows where the two are not one. */
    let words = if controls.spec_ctrl != 0 {
        [controls.spec_ctrl, controls.spec_ctrl & controls.spec_ctrl.wrapping_neg()]
    } else {
        [SG_NONE_OFFERED; 2]
    };
    let mut runs = alloc::vec::Vec::new();
    for word in words {
        match run_spec_vm(machine, word) {
            Ok(run) => {
                if let GuestStop::Refused(Refusal::NotOn(cpu)) = run.stopped.stop {
                    let _ = writeln!(out, "hv: guest {} not run -- the extension is not on for cpu {}: hv on first",
                                     SPEC_NAME, cpu);
                    return false;
                }
                runs.push(run);
            }
            Err(why) => {
                let _ = writeln!(out, "hv: guest {} FAILED -- {}", SPEC_NAME, why);
                return false;
            }
        }
    }
    let [a, b] = runs.as_slice() else {
        let _ = writeln!(out, "hv: guest {} FAILED -- {} VMs run, not two", SPEC_NAME, runs.len());
        return false;
    };
    let on = |c: Option<u32>| c.map_or(String::from("no cpu"), |c| alloc::format!("cpu {}", c));
    let _ = writeln!(out, "  ran on     {}, {} us -- vm A; vm B on {}, {} us", on(a.cpu), a.us, on(b.cpu), b.us);
    let _ = writeln!(out, "  exits      {} and {}: {} and {} rdmsr, {} and {} wrmsr, {} and {} refused",
                     a.counts.exits, b.counts.exits, a.counts.msr_read, b.counts.msr_read, a.counts.msr_write,
                     b.counts.msr_write, a.counts.msr_gp, b.counts.msr_gp);
    let _ = writeln!(out, "  controls   SPEC_CTRL {:#x}, PRED_CMD {:#x}; IBPBs asked {} and {}, answered {} and {}",
                     controls.spec_ctrl, controls.pred_cmd, a.asked, b.asked, a.answered, b.answered);
    let (mut says_a, mut says_b) = (String::new(), String::new());
    let _ = describe_stop(&a.stopped.stop, 1, SPEC_BUDGET_MS, &mut says_a);
    let _ = describe_stop(&b.stopped.stop, 1, SPEC_BUDGET_MS, &mut says_b);
    let _ = writeln!(out, "  stopped    vm A {}; vm B {}", says_a, says_b);

    match check_spec(a, b, controls, words) {
        Ok(checked) => {
            let _ = writeln!(out, "  checked    {}", checked);
            let _ = writeln!(out, "hv: guest {} ok", SPEC_NAME);
            true
        }
        Err(why) => {
            let _ = writeln!(out, "hv: guest {} FAILED -- {}", SPEC_NAME, why);
            for (name, run) in [("A", a), ("B", b)] {
                let _ = writeln!(out, "  vm {}'s results {:x?}, ran with {:x?}", name, run.slots, run.ran_with);
                let _ = writeln!(out, "  vm {}'s cpu {} as it stopped:", name, run.stopped.cpu);
                let _ = out.write_str(&run.stopped.dump);
            }
            false
        }
    }
}

/// Both VMs ran on one CPU to their halt; each was told exactly the
/// controls the host switches (`spec::guest_controls`); where SPEC_CTRL is
/// offered, each read it as 0 as it started -- the second where the first
/// had left its own -- read back every control it wrote, had bit 62
/// refused with its value kept, and ran under its bits over the host's,
/// and after its run the CPU's was the host's alone; where IBPB is offered,
/// each asked for three, and every one was answered by a barrier before
/// its next entry; a read of PRED_CMD and its bit 1 a #GP each, and where
/// neither MSR is offered every access to it a #GP; and the run loop saw
/// every RDMSR and WRMSR.
fn check_spec(a: &SpecRun, b: &SpecRun, controls: hvarch::x86::spec::Controls, words: [u64; 2])
    -> core::result::Result<String, String>
{
    let spec_ctrl = controls.spec_ctrl != 0;
    let ibpb = controls.pred_cmd & SG_PRED_IBPB != 0;
    let fault = |has: bool| if has { NO_FAULT } else { VECTOR_GP };
    if a.cpu.is_none() || a.cpu != b.cpu {
        return Err(alloc::format!("the VMs ran on {:?} and {:?}: not one CPU", a.cpu, b.cpu));
    }
    let vms = [("A", a, words[0]), ("B", b, words[1])];
    for (name, run, _) in vms {
        if !matches!(run.stopped.stop, GuestStop::Halted { .. }) || run.done != SG_MARK {
            return Err(alloc::format!("vm {} did not run to its halt: its mark is {:#x}", name, run.done));
        }
    }
    for (name, run, _) in vms {
        if run.told != controls {
            return Err(alloc::format!("vm {}'s CPUID promised SPEC_CTRL {:#x} and PRED_CMD {:#x}: wanted {:#x} and \
                                       {:#x}, what the host switches", name, run.told.spec_ctrl,
                                      run.told.pred_cmd, controls.spec_ctrl, controls.pred_cmd));
        }
    }
    /* What each was to see first -- 0 where the other had left its own --
     * before the rest. */
    for (name, run, _) in vms {
        let s = &run.slots;
        if s[SG_FIRST + 1] != fault(spec_ctrl) || (spec_ctrl && s[SG_FIRST] != 0) {
            return Err(alloc::format!("vm {}'s SPEC_CTRL as it started read {:#x} with fault {}: wanted 0, fault {}",
                                      name, s[SG_FIRST], Fault(s[SG_FIRST + 1]), Fault(fault(spec_ctrl))));
        }
    }
    for (name, run, word) in vms {
        let s = &run.slots;
        /* A read that does not fault reads its value back; one that faults
         * has none to read. */
        let read_ok = |at: usize, want: u64| {
            s[at + 1] == fault(spec_ctrl) && (!spec_ctrl || s[at] == want)
        };
        if s[SG_WRITE] != fault(spec_ctrl) || !read_ok(SG_BACK, word) || s[SG_BAD_WRITE] != VECTOR_GP
            || !read_ok(SG_AFTER_BAD, word)
        {
            return Err(alloc::format!("vm {}'s SPEC_CTRL: its write of {:#x} faulted with {}, read back {:#x} ({}), \
                                       the write with bit 62 faulted with {}, read again {:#x} ({}): wanted {} for \
                                       each but the write with bit 62, a #GP(0)", name, word, Fault(s[SG_WRITE]),
                                      s[SG_BACK], Fault(s[SG_BACK + 1]), Fault(s[SG_BAD_WRITE]), s[SG_AFTER_BAD],
                                      Fault(s[SG_AFTER_BAD + 1]), Fault(fault(spec_ctrl))));
        }
    }
    for (name, run, word) in vms {
        let host = hvarch::x86::spec::host_spec_ctrl();
        let want = host.map(|h| h | if spec_ctrl { word } else { 0 });
        if run.ran_with != want || run.held != host.map(|_| true) {
            return Err(alloc::format!("vm {}'s last entry ran under SPEC_CTRL {:x?}, read off the CPU, and the CPU's \
                                       after it was the host's: {:x?} -- wanted {:x?}, the host's {:x?} with its own \
                                       over it, and the host's alone after", name, run.ran_with, run.held, want,
                                      host));
        }
    }
    for (name, run, _) in vms {
        let s = &run.slots;
        let ibpbs = &s[SG_IBPBS..SG_IBPBS + SG_IBPBS_ASKED as usize];
        let asked = if ibpb { SG_IBPBS_ASKED } else { 0 };
        if ibpbs.iter().any(|&f| f != fault(ibpb)) || run.asked != asked || run.answered != asked
            || s[SG_PRED_READ] != VECTOR_GP || s[SG_PRED_BAD] != VECTOR_GP
        {
            return Err(alloc::format!("vm {}'s IBPBs faulted with {}, {} asked and {} answered, its read of \
                                       PRED_CMD with {} and its bit 1 with {}: wanted {} each, {} asked and answered, \
                                       and a #GP(0) for both", name, faults(ibpbs), run.asked, run.answered,
                                      Fault(s[SG_PRED_READ]), Fault(s[SG_PRED_BAD]), Fault(fault(ibpb)), asked));
        }
    }
    for (name, run, _) in vms {
        let c = &run.counts;
        /* SPEC_CTRL's write with bit 62 -- or where it is not offered all
         * five of its accesses -- PRED_CMD's read and bit 1, and its IBPBs
         * where IBPB is not offered. */
        let refused = if spec_ctrl { 1 } else { SG_SPEC_ACCESSES } + SG_PRED_REFUSED
            + if ibpb { 0 } else { SG_IBPBS_ASKED };
        if c.msr_read != SG_RDMSRS || c.msr_write != SG_WRMSRS || c.msr_gp != refused {
            return Err(alloc::format!("vm {}'s run loop saw {} RDMSRs and {} WRMSRs and refused {}: wanted {}, {} and \
                                       {}", name, c.msr_read, c.msr_write, c.msr_gp, SG_RDMSRS, SG_WRMSRS, refused));
        }
    }
    Ok(match (spec_ctrl, ibpb) {
        (false, false) => {
            let host = host_has().controls;
            alloc::format!("no speculation control offered, as the host switches none -- the CPU's own CPUID offers \
                            SPEC_CTRL {:#x} and PRED_CMD {:#x}: every access to SPEC_CTRL and PRED_CMD a #GP",
                           host.spec_ctrl, host.pred_cmd)
        }
        _ => alloc::format!("SPEC_CTRL {:#x} and PRED_CMD {:#x} offered, as the host switches them; vm B read \
                             SPEC_CTRL as 0 where vm A had left {:#x}, each read back its own ({:#x} and {:#x}) and \
                             ran under it over the host's, as read off the CPU, bit 62 refused, the CPU's the host's \
                             alone after; {} IBPBs asked each, all answered before the next entry; PRED_CMD's read \
                             and bit 1 a #GP", controls.spec_ctrl, controls.pred_cmd, words[0], words[0], words[1],
                            if ibpb { SG_IBPBS_ASKED } else { 0 }),
    })
}

/* ---- pkru: a guest's PKRU its own ---- */

const PKRU_NAME: &str = "pkru";
const PKRU_ABOUT: &str = "two CPUs taking turns on one host CPU, by IPI: each finds RDPKRU a #UD with CR4.PKE clear, \
                          and where its CPUID offers PKU sets PKE -- OSPKE with it -- one with PKRU in its XCR0 and \
                          one without, reads PKRU's component in leaf 0xD, finds PKRU 0 as it starts, and at every \
                          one of 64 turns finds its PKRU as it left it";

/* The avx guest's machine of two CPUs (`smp_board`), both of whose tasks
 * run on the one host CPU the guest is run on, the second brought up by
 * `AVX_AP_CODE` into this code's second way in -- so that each entry of one
 * finds the other's PKRU in the CPU, and has its own put back. Each CPU
 * turns its local APIC on, reads leaf 7's ECX, runs an RDPKRU with CR4.PKE
 * clear -- a #UD -- and sets OSFXSR, OSXMMEXCPT and OSXSAVE; then, where
 * its CPUID offers PKU: sets PKE, reads leaf 7's ECX again, makes XCR0 the
 * host's word at +0x44 -- the first's with PKRU in it, the second's the x87
 * alone -- reads leaf 0xD's subleaves 0 and 9, PKRU as it starts, and loads
 * the host's word at +0x40 into PKRU. Then 64 turns each, a turn the other's
 * IPI: PKRU checked against what it left -- a turn that finds otherwise
 * counted -- its word one key more and loaded, and the other's turn sent.
 * Each ends with its mark and halts. Assembled from this source with clang,
 * the offsets in the comments its listing's. */
const PKRU_CODE: &[u8] = &[
    0xEB, 0x15,                                             // 00: start: jmp bsp ; the first CPU's way in
    0x41, 0xBD, 0x00, 0x78, 0x00, 0x00,                     // 02: ap: mov r13d, 0x7800 ; the second's: its results
    0x45, 0x31, 0xF6,                                       // 08: xor r14d, r14d ; its peer: APIC ID 0
    0xE8, 0x9C, 0x00, 0x00, 0x00,                           // 0b: call setup
    0xE8, 0x6F, 0x01, 0x00, 0x00,                           // 10: call send ; up: the first CPU's turn
    0xEB, 0x65,                                             // 15: jmp rounds
    0x48, 0x8D, 0x05, 0x89, 0x01, 0x00, 0x00,               // 17: bsp: lea rax, [rip + ud] ; gate 6, #UD
    0xBF, 0x60, 0x60, 0x00, 0x00,                           // 1e: mov edi, 0x6060
    0xE8, 0xB4, 0x01, 0x00, 0x00,                           // 23: call gate
    0x48, 0x8D, 0x05, 0x83, 0x01, 0x00, 0x00,               // 28: lea rax, [rip + gp] ; gate 13, #GP
    0xBF, 0xD0, 0x60, 0x00, 0x00,                           // 2f: mov edi, 0x60D0
    0xE8, 0xA3, 0x01, 0x00, 0x00,                           // 34: call gate
    0x48, 0x8D, 0x05, 0x81, 0x01, 0x00, 0x00,               // 39: lea rax, [rip + ipi] ; gate 0x40, its peer's IPI
    0xBF, 0x00, 0x64, 0x00, 0x00,                           // 40: mov edi, 0x6400
    0xE8, 0x92, 0x01, 0x00, 0x00,                           // 45: call gate
    0x41, 0xBD, 0x00, 0x70, 0x00, 0x00,                     // 4a: mov r13d, 0x7000 ; its results
    0x41, 0xBE, 0x01, 0x00, 0x00, 0x00,                     // 50: mov r14d, 1 ; its peer: APIC ID 1
    0xE8, 0x51, 0x00, 0x00, 0x00,                           // 56: call setup
    0xB9, 0x30, 0x08, 0x00, 0x00,                           // 5b: mov ecx, 0x830 ; ICR, to APIC ID 1
    0xBA, 0x01, 0x00, 0x00, 0x00,                           // 60: mov edx, 1
    0xB8, 0x00, 0x45, 0x00, 0x00,                           // 65: mov eax, 0x4500 ; INIT, asserted
    0x0F, 0x30,                                             // 6a: wrmsr
    0xB8, 0x00, 0x85, 0x00, 0x00,                           // 6c: mov eax, 0x8500 ; INIT, de-asserted
    0x0F, 0x30,                                             // 71: wrmsr
    0xB8, 0x09, 0x06, 0x00, 0x00,                           // 73: mov eax, 0x0609 ; start-up at 0x9000
    0x0F, 0x30,                                             // 78: wrmsr
    0x0F, 0x30,                                             // 7a: wrmsr ; and again, as the MP protocol has it
    0x45, 0x31, 0xFF,                                       // 7c: rounds: xor r15d, r15d ; a turn: from its peer's IPI
    0xE8, 0x10, 0x01, 0x00, 0x00,                           // 7f: .round: call wait
    0xE8, 0xC6, 0x00, 0x00, 0x00,                           // 84: call verify
    0xE8, 0xDB, 0x00, 0x00, 0x00,                           // 89: call bump
    0xE8, 0xF1, 0x00, 0x00, 0x00,                           // 8e: call send
    0x41, 0xFF, 0xC7,                                       // 93: inc r15d
    0x45, 0x89, 0x7D, 0x70,                                 // 96: mov dword [r13 + 0x70], r15d
    0x41, 0x83, 0xFF, 0x40,                                 // 9a: cmp r15d, 64
    0x72, 0xDF,                                             // 9e: jb .Lround
    0x41, 0xC7, 0x45, 0x7C, 0x50, 0x4B, 0x52, 0x55,         // a0: mov dword [r13 + 0x7C], 0x55524B50 ; 'PKRU'
    0xFA,                                                   // a8: cli
    0xF4,                                                   // a9: .dead: hlt
    0xEB, 0xFD,                                             // aa: jmp .Ldead
    0x0F, 0x01, 0x1D, 0x4F, 0x01, 0x00, 0x00,               // ac: setup: lidt [rip + idtr]
    0xB9, 0x0F, 0x08, 0x00, 0x00,                           // b3: mov ecx, 0x80F ; SVR: its APIC on, or IPIs drop
    0xB8, 0xFF, 0x01, 0x00, 0x00,                           // b8: mov eax, 0x1FF
    0x31, 0xD2,                                             // bd: xor edx, edx
    0x0F, 0x30,                                             // bf: wrmsr
    0xB8, 0x07, 0x00, 0x00, 0x00,                           // c1: mov eax, 7
    0x31, 0xC9,                                             // c6: xor ecx, ecx
    0x0F, 0xA2,                                             // c8: cpuid
    0x41, 0x89, 0x4D, 0x00,                                 // ca: mov dword [r13 + 0x00], ecx ; leaf 7 ECX: PKU, no OSPKE
    0x31, 0xC9,                                             // ce: xor ecx, ecx
    0x0F, 0x01, 0xEE,                                       // d0: rdpkru ; CR4.PKE clear: a #UD
    0x0F, 0x20, 0xE0,                                       // d3: mov rax, cr4
    0x48, 0x0D, 0x00, 0x06, 0x04, 0x00,                     // d6: or rax, 0x40600 ; OSFXSR, OSXMMEXCPT and OSXSAVE
    0x0F, 0x22, 0xE0,                                       // dc: mov cr4, rax
    0x41, 0xF7, 0x45, 0x00, 0x08, 0x00, 0x00, 0x00,         // df: test dword [r13 + 0x00], 8 ; and where it has PKU:
    0x74, 0x65,                                             // e7: jz .Lnopku
    0x48, 0x0D, 0x00, 0x00, 0x40, 0x00,                     // e9: or rax, 0x400000 ; PKE
    0x0F, 0x22, 0xE0,                                       // ef: mov cr4, rax
    0xB8, 0x07, 0x00, 0x00, 0x00,                           // f2: mov eax, 7
    0x31, 0xC9,                                             // f7: xor ecx, ecx
    0x0F, 0xA2,                                             // f9: cpuid
    0x41, 0x89, 0x4D, 0x04,                                 // fb: mov dword [r13 + 0x04], ecx ; leaf 7 ECX: OSPKE with it
    0x41, 0x8B, 0x45, 0x44,                                 // ff: mov eax, dword [r13 + 0x44] ; its XCR0
    0x31, 0xC9,                                             // 103: xor ecx, ecx
    0x31, 0xD2,                                             // 105: xor edx, edx
    0x0F, 0x01, 0xD1,                                       // 107: xsetbv
    0x0F, 0x01, 0xD0,                                       // 10a: xgetbv
    0x41, 0x89, 0x45, 0x08,                                 // 10d: mov dword [r13 + 0x08], eax ; XCR0 now
    0xB8, 0x0D, 0x00, 0x00, 0x00,                           // 111: mov eax, 0xD
    0x31, 0xC9,                                             // 116: xor ecx, ecx
    0x0F, 0xA2,                                             // 118: cpuid
    0x41, 0x89, 0x45, 0x10,                                 // 11a: mov dword [r13 + 0x10], eax ; leaf 0xD: what is offered,
    0x41, 0x89, 0x5D, 0x14,                                 // 11e: mov dword [r13 + 0x14], ebx ; the area for its XCR0
    0x41, 0x89, 0x4D, 0x18,                                 // 122: mov dword [r13 + 0x18], ecx ; and for all of it
    0xB8, 0x0D, 0x00, 0x00, 0x00,                           // 126: mov eax, 0xD
    0xB9, 0x09, 0x00, 0x00, 0x00,                           // 12b: mov ecx, 9
    0x0F, 0xA2,                                             // 130: cpuid
    0x41, 0x89, 0x45, 0x20,                                 // 132: mov dword [r13 + 0x20], eax ; subleaf 9, PKRU's: its size
    0x41, 0x89, 0x5D, 0x24,                                 // 136: mov dword [r13 + 0x24], ebx ; and its offset
    0x31, 0xC9,                                             // 13a: xor ecx, ecx
    0x0F, 0x01, 0xEE,                                       // 13c: rdpkru
    0x41, 0x89, 0x45, 0x28,                                 // 13f: mov dword [r13 + 0x28], eax ; PKRU as it starts
    0x41, 0x8B, 0x45, 0x40,                                 // 143: mov eax, dword [r13 + 0x40] ; and its own
    0x31, 0xC9,                                             // 147: xor ecx, ecx
    0x31, 0xD2,                                             // 149: xor edx, edx
    0x0F, 0x01, 0xEF,                                       // 14b: wrpkru
    0xC3,                                                   // 14e: .nopku: ret
    0x41, 0xF7, 0x45, 0x00, 0x08, 0x00, 0x00, 0x00,         // 14f: verify: test dword [r13 + 0x00], 8 ; its PKRU as it left it?
    0x74, 0x0F,                                             // 157: jz .Lok
    0x31, 0xC9,                                             // 159: xor ecx, ecx
    0x0F, 0x01, 0xEE,                                       // 15b: rdpkru
    0x41, 0x3B, 0x45, 0x40,                                 // 15e: cmp eax, dword [r13 + 0x40]
    0x74, 0x04,                                             // 162: je .Lok
    0x41, 0xFF, 0x45, 0x74,                                 // 164: inc dword [r13 + 0x74]
    0xC3,                                                   // 168: .ok: ret
    0x41, 0xF7, 0x45, 0x00, 0x08, 0x00, 0x00, 0x00,         // 169: bump: test dword [r13 + 0x00], 8 ; its PKRU, one key more
    0x74, 0x10,                                             // 171: jz .Lsame
    0x41, 0x83, 0x45, 0x40, 0x04,                           // 173: add dword [r13 + 0x40], 4
    0x41, 0x8B, 0x45, 0x40,                                 // 178: mov eax, dword [r13 + 0x40]
    0x31, 0xC9,                                             // 17c: xor ecx, ecx
    0x31, 0xD2,                                             // 17e: xor edx, edx
    0x0F, 0x01, 0xEF,                                       // 180: wrpkru
    0xC3,                                                   // 183: .same: ret
    0xB9, 0x30, 0x08, 0x00, 0x00,                           // 184: send: mov ecx, 0x830 ; to its peer, vector 0x40
    0x44, 0x89, 0xF2,                                       // 189: mov edx, r14d
    0xB8, 0x40, 0x00, 0x00, 0x00,                           // 18c: mov eax, 0x40
    0x0F, 0x30,                                             // 191: wrmsr
    0xC3,                                                   // 193: ret
    0xFB,                                                   // 194: wait: sti ; until its peer's IPI
    0xF4,                                                   // 195: hlt
    0xFA,                                                   // 196: cli
    0x41, 0x83, 0x7D, 0x78, 0x00,                           // 197: cmp dword [r13 + 0x78], 0
    0x74, 0xF6,                                             // 19c: je wait
    0x41, 0xC7, 0x45, 0x78, 0x00, 0x00, 0x00, 0x00,         // 19e: mov dword [r13 + 0x78], 0
    0xC3,                                                   // 1a6: ret
    0x41, 0xFF, 0x45, 0x0C,                                 // 1a7: ud: inc dword [r13 + 0x0C] ; counted, and past it
    0x48, 0x83, 0x04, 0x24, 0x03,                           // 1ab: add qword [rsp], 3
    0x48, 0xCF,                                             // 1b0: iretq
    0x41, 0xFF, 0x45, 0x2C,                                 // 1b2: gp: inc dword [r13 + 0x2C] ; counted, and past it
    0x48, 0x83, 0xC4, 0x08,                                 // 1b6: add rsp, 8
    0x48, 0x83, 0x04, 0x24, 0x03,                           // 1ba: add qword [rsp], 3
    0x48, 0xCF,                                             // 1bf: iretq
    0x41, 0xC7, 0x45, 0x78, 0x01, 0x00, 0x00, 0x00,         // 1c1: ipi: mov dword [r13 + 0x78], 1 ; its peer is done
    0x50,                                                   // 1c9: push rax
    0x51,                                                   // 1ca: push rcx
    0x52,                                                   // 1cb: push rdx
    0xB9, 0x0B, 0x08, 0x00, 0x00,                           // 1cc: mov ecx, 0x80B ; EOI
    0x31, 0xC0,                                             // 1d1: xor eax, eax
    0x31, 0xD2,                                             // 1d3: xor edx, edx
    0x0F, 0x30,                                             // 1d5: wrmsr
    0x5A,                                                   // 1d7: pop rdx
    0x59,                                                   // 1d8: pop rcx
    0x58,                                                   // 1d9: pop rax
    0x48, 0xCF,                                             // 1da: iretq
    0x66, 0x89, 0x07,                                       // 1dc: gate: mov word [rdi], ax ; a gate for rax
    0x66, 0xC7, 0x47, 0x02, 0x08, 0x00,                     // 1df: mov word [rdi + 2], 0x08
    0x66, 0xC7, 0x47, 0x04, 0x00, 0x8E,                     // 1e5: mov word [rdi + 4], 0x8E00
    0x48, 0xC1, 0xE8, 0x10,                                 // 1eb: shr rax, 16
    0x66, 0x89, 0x47, 0x06,                                 // 1ef: mov word [rdi + 6], ax
    0x48, 0xC1, 0xE8, 0x10,                                 // 1f3: shr rax, 16
    0x89, 0x47, 0x08,                                       // 1f7: mov dword [rdi + 8], eax
    0xC7, 0x47, 0x0C, 0x00, 0x00, 0x00, 0x00,               // 1fa: mov dword [rdi + 12], 0
    0xC3,                                                   // 201: ret
    0x0F, 0x04,                                             // 202: idtr: dw 0x41 * 16 - 1 ; gates to 0x40
    0x00, 0x60, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,         // 204: dq 0x6000
];

/* What each CPU leaves at its results -- the first's at `RESULTS`, the
 * second's 0x800 bytes on: leaf 7's ECX before PKE and with it at +0 and +4;
 * XCR0 at +8; its #UDs and #GPs at +0xC and +0x2C; leaf 0xD's subleaf 0
 * EAX, EBX and ECX at +0x10; subleaf 9's EAX and EBX at +0x20; PKRU as it
 * started at +0x28; its turns, and those that found its PKRU otherwise, at
 * +0x70 and +0x74; 'PKRU' at +0x7C once done. What the host gives it: its
 * PKRU at +0x40, its XCR0 at +0x44. */
const PK_RESULTS: [u64; 2] = [RESULTS, RESULTS + 0x800];
const PK_LEAF7: u64 = 0x00;
const PK_XCR0: u64 = 0x08;
const PK_UD: u64 = 0x0C;
const PK_LEAF_D0: u64 = 0x10;
const PK_LEAF_D9: u64 = 0x20;
const PK_FIRST: u64 = 0x28;
const PK_GP: u64 = 0x2C;
const PK_OWN: u64 = 0x40;
const PK_WANT_XCR0: u64 = 0x44;
const PK_TURNS: u64 = 0x70;
const PK_WRONG: u64 = 0x74;
const PK_DONE: u64 = 0x7C;
const PK_MARK: u32 = u32::from_le_bytes(*b"PKRU");
const PK_TURNS_EACH: u32 = 64;
/// Each CPU's own: its first PKRU -- keys' rights in a pattern of its own,
/// key 0's left alone -- and its XCR0, the first's with PKRU in it.
const PK_CPUS: [(u32, u32); 2] = [(0x5555_5554, 0x203), (0xAAAA_AAA8, 0x1)];
/// Leaf 7 ECX: PKU, and OSPKE.
const LEAF7_PKU: u32 = 1 << 3;
const LEAF7_OSPKE: u32 = 1 << 4;
/// XSAVE's standard area for the x87 and SSE alone, and with AVX's after them.
const PK_LEGACY: u32 = 576;
const PK_WITH_AVX: u32 = 832;
const PKRU_BUDGET_MS: u64 = 10_000;

/// Run the pkru guest: its two CPUs on tasks of their own, both on the CPU
/// this runs on, through the run loop a Linux guest's go through.
#[inline(never)]
fn run_pkru(machine: &Arc<Machine>, out: &mut dyn Write) -> bool {
    let _ = writeln!(out, "hv: guest {} -- {}", PKRU_NAME, PKRU_ABOUT);
    let fail = |out: &mut dyn Write, why: &str| {
        let _ = writeln!(out, "hv: guest {} FAILED -- {}", PKRU_NAME, why);
        false
    };
    let Some(doorbells) = Doorbells::new(2) else { return fail(out, "out of memory") };
    let (guest, mut cpus) = match LinuxGuest::new(machine, MEMORY, false, 2, Arc::new(doorbells), true, false) {
        Ok(made) => made,
        Err(e) => return fail(out, &alloc::format!("could not be made: {}", e)),
    };
    let Some(ap) = second_cpu(&mut cpus) else { return fail(out, "no second CPU") };
    let Some(bsp) = cpus.first_mut() else { return fail(out, "no first CPU") };
    let m = guest.memory();
    let board = smp_board(m, &mut *bsp, PKRU_CODE, AVX_AP_CODE).and_then(|_| {
        for (&at, &(pkru, xcr0)) in PK_RESULTS.iter().zip(PK_CPUS.iter()) {
            m.write_obj(at + PK_OWN, &pkru)?;
            m.write_obj(at + PK_WANT_XCR0, &xcr0)?;
        }
        Ok(())
    });
    if let Err(e) = board {
        return fail(out, &alloc::format!("could not be made: {}", e));
    }
    let guest = Arc::new(guest);
    let (Some(ran0), Some(ran1)) =
        (kcore::sync::Mutex::new((Counts::default(), 0)), kcore::sync::Mutex::new((Counts::default(), 0)))
    else {
        return fail(out, "out of memory");
    };
    let ran = [Arc::new(ran0), Arc::new(ran1)];

    /* Both on this CPU: the second first, waiting for its start-up IPI, so
     * that the first never starts a CPU that has no task. */
    let here = CpuSet::one(kcore::cpu::id() as usize);
    let start = time::boot_time_ns();
    let deadline = start.saturating_add(PKRU_BUDGET_MS * kcore::consts::NS_PER_MS);
    let second = AvxCpu { guest: guest.clone(), cpus: ap, machine: machine.clone(), deadline, ran: ran[1].clone(),
                          sections: None };
    let Some(second) = kcore::task::spawn_on_with("hv/pkru/cpu1", here, second, avx_cpu) else {
        return fail(out, "no task for its second CPU");
    };
    let first = AvxCpu { guest: guest.clone(), cpus, machine: machine.clone(), deadline, ran: ran[0].clone(),
                         sections: None };
    let first = kcore::task::spawn_on_with("hv/pkru/cpu0", here, first, avx_cpu);
    if first.is_none() {
        guest.stop(GuestStop::Requested);
    }
    /* Dropping each handle waits for its task. */
    drop(second);
    let Some(first) = first else { return fail(out, "no task for its first CPU") };
    drop(first);
    let ns = time::boot_time_ns().saturating_sub(start);
    let (counts, loads): ([Counts; 2], [u64; 2]) = {
        let (a, b) = (*ran[0].lock(), *ran[1].lock());
        ([a.0, b.0], [a.1, b.1])
    };
    let stopped = guest.take_stopped()
        .unwrap_or(Stopped { stop: GuestStop::Requested, cpu: 0, dump: String::new() });
    if let GuestStop::Refused(Refusal::NotOn(cpu)) = stopped.stop {
        let _ = writeln!(out, "hv: guest {} not run -- the extension is not on for cpu {}: hv on first", PKRU_NAME,
                         cpu);
        return false;
    }
    let hosts: alloc::vec::Vec<Option<u32>> = guest.cpu_states().iter().map(|&(_, h)| h).collect();
    let on = |c: Option<&Option<u32>>| match c {
        Some(Some(h)) => alloc::format!("cpu {}", h),
        _ => String::from("no cpu"),
    };
    let _ = writeln!(out, "  ran on     {} and {}, {} us", on(hosts.first()), on(hosts.get(1)),
                     ns / kcore::consts::NS_PER_US);
    let _ = writeln!(out, "  exits      cpu 0: {} ({} IPIs sent, {} hlt); cpu 1: {} ({} IPIs sent, {} hlt)",
                     counts[0].exits, counts[0].ipi_sent, counts[0].hlt, counts[1].exits, counts[1].ipi_sent,
                     counts[1].hlt);
    let _ = writeln!(out, "  registers  put back into the CPU {} times for cpu 0, {} for cpu 1", loads[0], loads[1]);
    let mut says = String::new();
    let _ = describe_stop(&stopped.stop, 2, PKRU_BUDGET_MS, &mut says);
    let _ = writeln!(out, "  stopped    {}", says);

    match check_pkru(guest.memory(), &stopped, loads, &hosts) {
        Ok(checked) => {
            let _ = writeln!(out, "  checked    {}", checked);
            let _ = writeln!(out, "hv: guest {} ok", PKRU_NAME);
            true
        }
        Err(why) => {
            let _ = writeln!(out, "hv: guest {} FAILED -- {}", PKRU_NAME, why);
            let _ = writeln!(out, "  cpu {} as it stopped:", stopped.cpu);
            let _ = out.write_str(&stopped.dump);
            false
        }
    }
}

/// What one CPU of the pkru guest left, read out of its results.
struct PkruSeen {
    leaf7: [u32; 2],
    xcr0: u32,
    ud: u32,
    gp: u32,
    leaf_d0: [u32; 3],
    leaf_d9: [u32; 2],
    first: u32,
    turns: u32,
    wrong: u32,
    done: u32,
}

fn pkru_seen(m: &GuestMemory, at: u64) -> core::result::Result<PkruSeen, String> {
    let unread = |e: hvarch::Error| alloc::format!("its results cannot be read: {}", e);
    let word = |off: u64| m.read_obj::<u32>(at + off).map_err(unread);
    Ok(PkruSeen {
        leaf7: [word(PK_LEAF7)?, word(PK_LEAF7 + 4)?],
        xcr0: word(PK_XCR0)?,
        ud: word(PK_UD)?,
        gp: word(PK_GP)?,
        leaf_d0: [word(PK_LEAF_D0)?, word(PK_LEAF_D0 + 4)?, word(PK_LEAF_D0 + 8)?],
        leaf_d9: [word(PK_LEAF_D9)?, word(PK_LEAF_D9 + 4)?],
        first: word(PK_FIRST)?,
        turns: word(PK_TURNS)?,
        wrong: word(PK_WRONG)?,
        done: word(PK_DONE)?,
    })
}

/// Both CPUs ran on one host CPU to their halt; each found RDPKRU a #UD with
/// CR4.PKE clear; and where PKU is switched for a guest (`fp::offered`),
/// each was told PKU and no OSPKE, then OSPKE with PKE set, made XCR0 its
/// own -- PKRU in the first's, not in the second's -- was told leaf 0xD's
/// components and sizes, PKRU's at the host's offset, found PKRU 0 as it
/// started, though the other's was in the CPU, and at every one of its 64
/// turns its own as it left it, put back by the host each time the other had
/// had the CPU. Where PKU is not switched, it was told no PKU, and only took
/// its turns.
fn check_pkru(m: &GuestMemory, stopped: &Stopped, loads: [u64; 2], hosts: &[Option<u32>])
    -> core::result::Result<String, String>
{
    if !matches!(stopped.stop, GuestStop::Halted { .. }) {
        return Err(String::from("it did not run to its halt"));
    }
    if hosts.len() != 2 || hosts[0].is_none() || hosts[0] != hosts[1] {
        return Err(alloc::format!("its CPUs ran on {:?}: not both on one host CPU", hosts));
    }
    let seen = [pkru_seen(m, PK_RESULTS[0])?, pkru_seen(m, PK_RESULTS[1])?];
    for (i, s) in seen.iter().enumerate() {
        if s.done != PK_MARK || s.turns != PK_TURNS_EACH {
            return Err(alloc::format!("cpu {} did not take all its turns: {} of {}, its mark {:#x}", i, s.turns,
                                      PK_TURNS_EACH, s.done));
        }
    }
    let offered = hvarch::x86::fp::offered();
    let pku = offered & hvarch::x86::fp::XCR0_PKRU != 0;
    for (i, s) in seen.iter().enumerate() {
        if s.ud != 1 || s.gp != 0 {
            return Err(alloc::format!("cpu {} took {} #UDs and {} #GPs: wanted one, its RDPKRU with CR4.PKE clear, \
                                       and none", i, s.ud, s.gp));
        }
        if s.leaf7[0] & (LEAF7_PKU | LEAF7_OSPKE) != if pku { LEAF7_PKU } else { 0 } {
            return Err(alloc::format!("cpu {}'s leaf 7 ECX was {:#x} before CR4.PKE: wanted PKU {}, and no OSPKE",
                                      i, s.leaf7[0], if pku { "offered" } else { "not offered" }));
        }
    }
    if !pku {
        return Ok(alloc::format!("no PKU offered, as this CPU switches no PKRU -- its own CPUID {} PKU: RDPKRU a #UD; \
                                  all {} turns each taken", has(host_has().pku), PK_TURNS_EACH));
    }
    /* The area's sizes, as a CPU computes them: AVX's end, or PKRU's past it,
     * at the offset the host's CPUID gives it. */
    let (pkru_size, pkru_offset) = hvarch::x86::cpu::cpuid_count(0xD, 9).map_or((0, 0), |c| (c.eax, c.ebx));
    let size = |xcr0: u64| {
        let avx = if xcr0 & hvarch::x86::fp::XCR0_AVX != 0 { PK_WITH_AVX } else { PK_LEGACY };
        if xcr0 & hvarch::x86::fp::XCR0_PKRU != 0 { avx.max(pkru_offset.saturating_add(pkru_size)) } else { avx }
    };
    for (i, (s, &(_, xcr0))) in seen.iter().zip(PK_CPUS.iter()).enumerate() {
        if s.leaf7[1] & (LEAF7_PKU | LEAF7_OSPKE) != LEAF7_PKU | LEAF7_OSPKE || s.xcr0 != xcr0 {
            return Err(alloc::format!("cpu {}'s leaf 7 ECX was {:#x} with CR4.PKE, and its XCR0 {:#x}: wanted PKU \
                                       and OSPKE, and {:#x}", i, s.leaf7[1], s.xcr0, xcr0));
        }
        let want_d0 = [offered as u32, size(u64::from(xcr0)), size(offered)];
        if s.leaf_d0 != want_d0 || s.leaf_d9 != [pkru_size, pkru_offset] {
            return Err(alloc::format!("cpu {}'s leaf 0xD: subleaf 0 {:#x?}, subleaf 9 {:#x?}: wanted {:#x?} and {:#x?}",
                                      i, s.leaf_d0, s.leaf_d9, want_d0, [pkru_size, pkru_offset]));
        }
    }
    for (i, s) in seen.iter().enumerate() {
        if s.first != 0 {
            return Err(alloc::format!("cpu {} found PKRU {:#x} as it started: another's", i, s.first));
        }
    }
    for (i, s) in seen.iter().enumerate() {
        if s.wrong != 0 {
            return Err(alloc::format!("cpu {} found its PKRU other than it left it at {} of its {} turns", i,
                                      s.wrong, s.turns));
        }
    }
    for (i, &n) in loads.iter().enumerate() {
        if n < u64::from(PK_TURNS_EACH) {
            return Err(alloc::format!("cpu {}'s registers were put back into the CPU {} times, fewer than its {} \
                                       turns: the CPUs did not take turns on it", i, n, PK_TURNS_EACH));
        }
    }
    Ok(alloc::format!("PKU offered, OSPKE with CR4.PKE, XCR0 0x203 and 1, PKRU's component of {} bytes at {}; PKRU \
                       0 at each CPU's start, and its own at all {} of its turns, put back {} and {} times",
                      pkru_size, pkru_offset, PK_TURNS_EACH, loads[0], loads[1]))
}

/* ---- cr4: the guest's CR4 its own to read, MCE the host's to keep ---- */

const CR4_NAME: &str = "cr4";
const CR4_ABOUT: &str = "a guest's CR4: MCE cleared in what it reads back and kept in the CPU's, and a bit its CPUID \
                         does not offer, PAE cleared in long mode and a reserved bit each a #GP";

/* A Linux guest's CPU, one, in long mode with an IDT of its own, whose #GP
 * handler counts each, ORs its error code into what the others' left and
 * steps over the 3-byte `mov` that raised it. It reads CR4; writes PAE
 * alone, MCE cleared; then PAE and a bit its CPUID does not offer, which
 * the host gives it at +0x37 -- the `mov`'s immediate (`cr4_refused_bit`);
 * then 0, PAE cleared in long mode; then PAE and PGE through R9, read back
 * through R13; then a bit above 31 -- reading CR4 after each -- and leaves
 * its mark and halts. Assembled from this source with clang, the offsets in
 * the comments its listing's. */
const CR4_CODE: &[u8] = &[
    0x48, 0x8D, 0x05, 0xB5, 0x00, 0x00, 0x00,               // 00: lea rax, [rip + gp] ; gate 13, #GP
    0xBF, 0xD0, 0xA0, 0x00, 0x00,                           // 07: mov edi, 0xA0D0
    0xE8, 0x85, 0x00, 0x00, 0x00,                           // 0c: call gate
    0x0F, 0x01, 0x1D, 0xC4, 0x00, 0x00, 0x00,               // 11: lidt [rip + idtr]
    0x0F, 0x20, 0xE0,                                       // 18: mov rax, cr4
    0x48, 0x89, 0x04, 0x25, 0x08, 0x70, 0x00, 0x00,         // 1b: mov qword [0x7008], rax ; as it started
    0xB8, 0x20, 0x00, 0x00, 0x00,                           // 23: mov eax, 0x20 ; PAE alone: MCE cleared
    0x0F, 0x22, 0xE0,                                       // 28: mov cr4, rax
    0x0F, 0x20, 0xE0,                                       // 2b: mov rax, cr4
    0x48, 0x89, 0x04, 0x25, 0x10, 0x70, 0x00, 0x00,         // 2e: mov qword [0x7010], rax
    0xB8, 0x20, 0x00, 0x40, 0x00,                           // 36: mov eax, 0x400020 ; and PKE or CET: #GP
    0x0F, 0x22, 0xE0,                                       // 3b: mov cr4, rax
    0x0F, 0x20, 0xE0,                                       // 3e: mov rax, cr4
    0x48, 0x89, 0x04, 0x25, 0x18, 0x70, 0x00, 0x00,         // 41: mov qword [0x7018], rax
    0x31, 0xC0,                                             // 49: xor eax, eax ; PAE cleared in long mode: #GP
    0x0F, 0x22, 0xE0,                                       // 4b: mov cr4, rax
    0x0F, 0x20, 0xE0,                                       // 4e: mov rax, cr4
    0x48, 0x89, 0x04, 0x25, 0x20, 0x70, 0x00, 0x00,         // 51: mov qword [0x7020], rax
    0x41, 0xB9, 0xA0, 0x00, 0x00, 0x00,                     // 59: mov r9d, 0xA0 ; PAE and PGE
    0x41, 0x0F, 0x22, 0xE1,                                 // 5f: mov cr4, r9
    0x41, 0x0F, 0x20, 0xE5,                                 // 63: mov r13, cr4
    0x4C, 0x89, 0x2C, 0x25, 0x28, 0x70, 0x00, 0x00,         // 67: mov qword [0x7028], r13
    0x48, 0xB8, 0xA0, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, // 6f: mov rax, 0x1000000A0 ; bit 32: #GP
    0x0F, 0x22, 0xE0,                                       // 79: mov cr4, rax
    0x0F, 0x20, 0xE0,                                       // 7c: mov rax, cr4
    0x48, 0x89, 0x04, 0x25, 0x30, 0x70, 0x00, 0x00,         // 7f: mov qword [0x7030], rax
    0xC7, 0x04, 0x25, 0x38, 0x70, 0x00, 0x00,               // 87: mov dword [0x7038], 'CR4!'
    0x43, 0x52, 0x34, 0x21,
    0xFA,                                                   // 92: cli
    0xF4,                                                   // 93: .dead: hlt
    0xEB, 0xFD,                                             // 94: jmp .dead
    0x66, 0x89, 0x07,                                       // 96: gate: mov word [rdi], ax ; an interrupt gate for rax
    0x66, 0xC7, 0x47, 0x02, 0x08, 0x00,                     // 99: mov word [rdi + 2], 0x08
    0x66, 0xC7, 0x47, 0x04, 0x00, 0x8E,                     // 9f: mov word [rdi + 4], 0x8E00
    0x48, 0xC1, 0xE8, 0x10,                                 // a5: shr rax, 16
    0x66, 0x89, 0x47, 0x06,                                 // a9: mov word [rdi + 6], ax
    0x48, 0xC1, 0xE8, 0x10,                                 // ad: shr rax, 16
    0x89, 0x47, 0x08,                                       // b1: mov dword [rdi + 8], eax
    0xC7, 0x47, 0x0C, 0x00, 0x00, 0x00, 0x00,               // b4: mov dword [rdi + 12], 0
    0xC3,                                                   // bb: ret
    0x50,                                                   // bc: gp: push rax
    0xFF, 0x04, 0x25, 0x00, 0x70, 0x00, 0x00,               // bd: inc dword [0x7000] ; how many
    0x8B, 0x44, 0x24, 0x08,                                 // c4: mov eax, dword [rsp + 8] ; its error code,
    0x09, 0x04, 0x25, 0x04, 0x70, 0x00, 0x00,               // c8: or dword [0x7004], eax ; with the others'
    0x48, 0x83, 0x44, 0x24, 0x10, 0x03,                     // cf: add qword [rsp + 16], 3 ; past the mov
    0x58,                                                   // d5: pop rax
    0x48, 0x83, 0xC4, 0x08,                                 // d6: add rsp, 8 ; the error code
    0x48, 0xCF,                                             // da: iretq
    0xDF, 0x00,                                             // dc: idtr: dw 0xDF ; fourteen gates
    0x00, 0xA0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,         // dq 0xA000
];

/* What the guest leaves at `RESULTS`: the #GPs its handler took at +0, their
 * error codes ORed at +4, the six CR4s it read at +8 on, and 'CR4!' at +0x38
 * once done. */
const CR4_GPS: u64 = RESULTS;
const CR4_ERROR: u64 = RESULTS + 0x4;
const CR4_READS: u64 = RESULTS + 0x8;
const CR4_DONE: u64 = RESULTS + 0x38;
const CR4_MARK: u32 = u32::from_le_bytes(*b"CR4!");
/// How many CR4s it reads, how many times it writes it, and how many of the
/// writes a CPU refuses: PKE or CET, PAE cleared, bit 32.
const CR4_READ_COUNT: usize = 6;
const CR4_WRITE_COUNT: u64 = 5;
const CR4_REFUSED: u32 = 3;
/// Of those, the ones no CR4 takes in long mode on any CPU -- PAE cleared,
/// a bit above 31 -- which an AMD CPU may refuse itself, before its
/// intercept: the AX41's Zen 2 does, under KVM, and QEMU's TCG leaves them
/// to the host. PKE or CET is refused only because the guest's CPUID does
/// not offer it, and that is the host's to do wherever it runs.
const CR4_CPU_REFUSABLE: u64 = 2;
/// Under VT-x, which stops a guest at a write that changes a bit the host
/// keeps and answers its reads from the read shadow: the writes that stop
/// it -- MCE cleared, PKE or CET, bit 32 -- and of those the ones refused. PAE
/// cleared is the CPU's own #GP, and PGE set the CPU's own write.
const CR4_VMX_EXITS: u64 = 3;
const CR4_VMX_REFUSED: u64 = 2;
/// VMX's bit, set in the CR4 a guest runs with under VT-x.
const CR4_VMXE: u64 = 1 << 13;
const CR4_BUDGET_MS: u64 = 10_000;
/* CR4's bits as the guest has them. */
const CR4_PAE: u64 = 1 << 5;
const CR4_MCE: u64 = 1 << 6;
const CR4_PGE: u64 = 1 << 7;
/// Where the guest's code keeps the bit its CPUID does not offer -- with
/// PAE, the immediate of its `mov` at 0x36 -- and the two it may be.
const CR4_REFUSED_AT: u64 = ENTRY + 0x37;
const CR4_PKE: u64 = 1 << 22;
const CR4_CET: u64 = 1 << 23;

/// The CR4 bit the cr4 guest writes that its CPUID does not offer: PKE where
/// it is not offered PKU -- a Zen 2, which leaves a write of PKE to its
/// intercept where it refuses CET's itself, before it, as it does bit 32 --
/// and CET where it is, which no guest is offered.
fn cr4_refused_bit() -> u64 {
    if crate::policy::cr4_allowed() & CR4_PKE == 0 { CR4_PKE } else { CR4_CET }
}

/// Run the cr4 guest: one CPU, through the run loop a Linux guest's go
/// through, where AMD-V stops it at every `mov` of CR4 and VT-x at every
/// write that changes a bit the host keeps.
#[inline(never)]
fn run_cr4(machine: &Arc<Machine>, out: &mut dyn Write) -> bool {
    let _ = writeln!(out, "hv: guest {} -- {}", CR4_NAME, CR4_ABOUT);
    let fail = |out: &mut dyn Write, why: &str| {
        let _ = writeln!(out, "hv: guest {} FAILED -- {}", CR4_NAME, why);
        false
    };
    let Some(doorbells) = Doorbells::new(1) else { return fail(out, "out of memory") };
    let (guest, mut cpus) = match LinuxGuest::new(machine, MEMORY, false, 1, Arc::new(doorbells), false, false) {
        Ok(made) => made,
        Err(e) => return fail(out, &alloc::format!("could not be made: {}", e)),
    };
    let Some(bsp) = cpus.first_mut() else { return fail(out, "no CPU") };
    let refused = cr4_refused_bit();
    /* PAE and the bit, in 32 bits: the immediate of a `mov eax`. */
    let immediate = (CR4_PAE | refused) as u32;
    if let Err(e) = one_cpu_board(guest.memory(), &mut *bsp, CR4_CODE)
        .and_then(|_| guest.memory().write_obj(CR4_REFUSED_AT, &immediate))
    {
        return fail(out, &alloc::format!("could not be made: {}", e));
    }
    let vmx = matches!(machine.ext(), Ok(hvarch::Ext::Vmx));
    let start = time::boot_time_ns();
    let deadline = start.saturating_add(CR4_BUDGET_MS * kcore::consts::NS_PER_MS);
    let counts = guest.run(&mut *bsp, machine, deadline, &Quiet);
    /* The CR4 the guest believes it has, the one the CPU ran it with, and
     * whether its VMCB asked to stop its reads of CR4 -- its VMCS, to keep
     * MCE for the host. */
    let backend = bsp.backend_mut();
    let held = Held {
        believed: backend.cr4(),
        register: backend.cr4_register(),
        reads_asked: match &*backend {
            Backend::Svm(v) => v.control().intercept_cr & hvarch::x86::svm::vmcb::intercept::cr::READ_CR4 != 0,
            Backend::Vmx(v) => v.cr4_mask() & CR4_MCE != 0,
        },
    };
    drop(cpus);
    let ns = time::boot_time_ns().saturating_sub(start);
    let stopped = guest.take_stopped()
        .unwrap_or(Stopped { stop: GuestStop::Requested, cpu: 0, dump: String::new() });
    if let GuestStop::Refused(Refusal::NotOn(cpu)) = stopped.stop {
        let _ = writeln!(out, "hv: guest {} not run -- the extension is not on for cpu {}: hv on first", CR4_NAME, cpu);
        return false;
    }
    let host = guest.cpu_states().first().and_then(|&(_, h)| h);
    match host {
        Some(h) => { let _ = writeln!(out, "  ran on     cpu {}, {} us", h, ns / kcore::consts::NS_PER_US); }
        None => { let _ = writeln!(out, "  ran on     no cpu, {} us", ns / kcore::consts::NS_PER_US); }
    }
    let _ = writeln!(out, "  exits      {}, {} of CR4 performed, {} refused", counts.exits, counts.cr4, counts.cr4_gp);
    let mut says = String::new();
    let _ = describe_stop(&stopped.stop, 1, CR4_BUDGET_MS, &mut says);
    let _ = writeln!(out, "  stopped    {}", says);

    match check_cr4(guest.memory(), &stopped, &counts, &held, vmx, refused) {
        Ok(checked) => {
            let _ = writeln!(out, "  checked    {}", checked);
            let _ = writeln!(out, "hv: guest {} ok", CR4_NAME);
            true
        }
        Err(why) => {
            let _ = writeln!(out, "hv: guest {} FAILED -- {}", CR4_NAME, why);
            let _ = writeln!(out, "  cpu {} as it stopped:", stopped.cpu);
            let _ = out.write_str(&stopped.dump);
            false
        }
    }
}

/// What the host held of the cr4 guest's CPU when it stopped.
struct Held {
    /// The CR4 the guest believes it has.
    believed: u64,
    /// The CR4 the CPU ran it with.
    register: u64,
    /// Its VMCB asked the CPU to stop it at a read of CR4; its VMCS keeps
    /// MCE in the guest/host mask.
    reads_asked: bool,
}

/// Whether this machine is QEMU's TCG, by its hypervisor leaf's signature:
/// whose AMD-V checks a `mov` from any control register against CR0's read
/// intercept, not the register's own -- its decoder adds the register's
/// number to the exit code only when the code is not 0, and a read of CR0's
/// is (`decode_op` in QEMU 10.2's `target/i386/tcg/decode-new.c.inc`) -- and
/// so never stops a guest at a read of CR4. A real AMD CPU, and KVM's
/// nested AMD-V, do.
fn under_qemu_tcg() -> bool {
    hvarch::x86::cpu::hypervisor_signature() == Some(*b"TCGTCGTCGTCG")
}

/// Under AMD-V: the guest read back what it wrote -- MCE cleared, then PGE
/// set -- while the CPU's CR4 kept MCE; PKE or CET, which its CPUID does not
/// offers, PAE cleared in long mode and bit 32 were each a #GP, with no
/// error code, CR4 as it was; and every read and write was performed by the
/// host, but for the two refusals a CPU may make itself before its
/// intercept (`CR4_CPU_REFUSABLE`). On QEMU's TCG, which does not stop a
/// guest at a read of CR4 though its VMCB asks (`under_qemu_tcg`), the
/// reads are the CPU's own, and give the register, MCE in it; the writes
/// are the host's all the same. Under
/// VT-x the same CR4s read back -- the read shadow's, its reads stopped
/// nowhere -- while the CPU's kept MCE: the three writes that changed a bit
/// the host keeps stopped and performed by the host, PKE or CET and bit 32
/// refused, and PAE cleared in long mode the CPU's own #GP.
fn check_cr4(m: &GuestMemory, stopped: &Stopped, counts: &Counts, held: &Held, vmx: bool, refused: u64)
    -> core::result::Result<String, String>
{
    let refused = if refused == CR4_PKE { "PKE" } else { "CET" };
    let unread = |e: hvarch::Error| alloc::format!("its results cannot be read: {}", e);
    if !matches!(stopped.stop, GuestStop::Halted { .. }) {
        return Err(String::from("it did not run to its halt"));
    }
    let done = m.read_obj::<u32>(CR4_DONE).map_err(unread)?;
    let gps = m.read_obj::<u32>(CR4_GPS).map_err(unread)?;
    let error = m.read_obj::<u32>(CR4_ERROR).map_err(unread)?;
    let mut reads = [0u64; CR4_READ_COUNT];
    for (i, r) in reads.iter_mut().enumerate() {
        *r = m.read_obj::<u64>(CR4_READS + 8 * i as u64).map_err(unread)?;
    }
    if done != CR4_MARK {
        return Err(alloc::format!("its mark is {:#x}", done));
    }
    if vmx {
        let want = [CR4_PAE | CR4_MCE, CR4_PAE, CR4_PAE, CR4_PAE, CR4_PAE | CR4_PGE, CR4_PAE | CR4_PGE];
        if !held.reads_asked {
            return Err(String::from("its VMCS does not keep CR4.MCE for the host"));
        }
        if reads != want {
            return Err(alloc::format!("it read CR4 {:#x?}, not {:#x?}", reads, want));
        }
        if gps != CR4_REFUSED || error != 0 {
            return Err(alloc::format!("its #GPs were {}, their error codes ORed {:#x}: wanted {} and 0", gps, error,
                                      CR4_REFUSED));
        }
        if held.believed != CR4_PAE | CR4_PGE || held.register & !CR4_VMXE != CR4_PAE | CR4_PGE | CR4_MCE {
            return Err(alloc::format!("it believes CR4 is {:#x} and the CPU ran it with {:#x}: wanted {:#x}, and \
                                       that with MCE", held.believed, held.register, CR4_PAE | CR4_PGE));
        }
        if counts.cr4 != CR4_VMX_EXITS || counts.cr4_gp != CR4_VMX_REFUSED {
            return Err(alloc::format!("the host performed {} of its CR4 writes and refused {}: wanted {} and {}",
                                      counts.cr4, counts.cr4_gp, CR4_VMX_EXITS, CR4_VMX_REFUSED));
        }
        return Ok(alloc::format!("it read back what it wrote, MCE cleared and then PGE set -- the read shadow's -- \
                                  while the CPU's CR4 kept MCE; the three writes of a bit the host keeps the host's, \
                                  {} and bit 32 each a #GP, and PAE cleared the CPU's own #GP, CR4 as it was",
                                 refused));
    }
    if !held.reads_asked {
        return Err(String::from("its VMCB does not ask to stop it at a read of CR4"));
    }
    /* What it reads: the CR4 it wrote, its reads stopped and answered by the
     * host -- or on QEMU's TCG, the register's, MCE in it. */
    let tcg = under_qemu_tcg();
    let (want, performed) = if tcg {
        ([CR4_PAE | CR4_MCE, CR4_PAE | CR4_MCE, CR4_PAE | CR4_MCE, CR4_PAE | CR4_MCE,
          CR4_PAE | CR4_PGE | CR4_MCE, CR4_PAE | CR4_PGE | CR4_MCE], CR4_WRITE_COUNT)
    } else {
        ([CR4_PAE | CR4_MCE, CR4_PAE, CR4_PAE, CR4_PAE, CR4_PAE | CR4_PGE, CR4_PAE | CR4_PGE],
         CR4_READ_COUNT as u64 + CR4_WRITE_COUNT)
    };
    if reads != want {
        return Err(alloc::format!("it read CR4 {:#x?}, not {:#x?}{}", reads, want,
                                  if tcg { ", the register's on QEMU's TCG" } else { "" }));
    }
    if gps != CR4_REFUSED || error != 0 {
        return Err(alloc::format!("its #GPs were {}, their error codes ORed {:#x}: wanted {} and 0", gps, error,
                                  CR4_REFUSED));
    }
    if held.believed != CR4_PAE | CR4_PGE || held.register != CR4_PAE | CR4_PGE | CR4_MCE {
        return Err(alloc::format!("it believes CR4 is {:#x} and the CPU ran it with {:#x}: wanted {:#x}, and that \
                                   with MCE", held.believed, held.register, CR4_PAE | CR4_PGE));
    }
    /* What did not reach the host is what the CPU refused itself: no more
     * than it may, and with what the host refused, every refusal the
     * guest's handler took. */
    let by_cpu = performed.saturating_sub(counts.cr4);
    if counts.cr4 > performed || by_cpu > CR4_CPU_REFUSABLE || counts.cr4_gp + by_cpu != u64::from(CR4_REFUSED) {
        return Err(alloc::format!("the host performed {} of its CR4 accesses and refused {}: wanted {} and {}, or \
                                   up to {} fewer of each, refused by the CPU itself",
                                  counts.cr4, counts.cr4_gp, performed, CR4_REFUSED, CR4_CPU_REFUSABLE));
    }
    let writes = alloc::format!("while the CPU's CR4 kept MCE; {}, PAE cleared and bit 32 each a #GP, CR4 as it was",
                                refused);
    let own = if by_cpu == 0 {
        String::new()
    } else {
        alloc::format!(" -- {} of them the CPU's own, before its intercept", by_cpu)
    };
    Ok(if tcg {
        alloc::format!("its writes the host's, MCE cleared in the CR4 the host keeps for it, {}{} -- its reads the \
                        CPU's own, QEMU's TCG not stopping a read of CR4 though the VMCB asks", writes, own)
    } else {
        alloc::format!("it read back what it wrote, MCE cleared and then PGE set, {}{}", writes, own)
    })
}

/* ---- msr: the MSRs a guest is answered, a #GP for every other ---- */

const MSR_NAME: &str = "msr";
const MSR_ABOUT: &str = "a guest's MSRs: VIRT_SPEC_CTRL, FLUSH_CMD and an invalid variable MTRR base, each a #GP; \
                         MTRRcap, DEF_TYPE and fixed and variable MTRRs read back after writing; the machine-check \
                         registers and the PAT answered; and CPUID with no VIRT_SSBD, no INVLPGB and no PMU in it";

/* A Linux guest's CPU, one, in long mode with an IDT of its own, whose #GP
 * handler counts each, keeps the MSR it was refused (ECX, eight at most),
 * ORs its error code into what the others' left, and steps over the 2-byte
 * `rdmsr` or `wrmsr` that raised it. It reads AMD's VIRT_SPEC_CTRL and
 * writes an L1D flush to FLUSH_CMD -- neither offered, where SPEC_CTRL and
 * PRED_CMD may be (the `spec` guest's); reads AMD's LS_CFG, which this
 * policy names for no CPU; reads MTRRcap, turns MTRRs on write-back and
 * reads DEF_TYPE, a fixed register and a variable base and mask back; an
 * invalid base's top bit is a #GP; reads MCG_CAP, MCG_STATUS and the PAT;
 * turns the MTRRs off and reads DEF_TYPE again; then asks
 * CPUID for 0x8000_0008, 0xA, 0 and 1 -- and leaves its mark and halts.
 * Assembled from this source with clang, the offsets in the comments its
 * listing's. */
const MSR_CODE: &[u8] = &[
    0x48, 0x8d, 0x05, 0xac, 0x01, 0x00, 0x00,               // 00: lea rax, [rip + gp]
    0xbf, 0xd0, 0xa0, 0x00, 0x00,                           // 07: mov edi, 0xA0D0
    0xe8, 0x7c, 0x01, 0x00, 0x00,                           // 0c: call gate
    0x0f, 0x01, 0x1d, 0xcc, 0x01, 0x00, 0x00,               // 11: lidt [rip + idtr]
    0xb9, 0x1f, 0x01, 0x01, 0xc0, 0x0f, 0x32,               // 18: VIRT_SPEC_CTRL: #GP
    0xb9, 0x0b, 0x01, 0x00, 0x00, 0xb8, 0x01, 0x00, 0x00, 0x00, 0x31, 0xd2, 0x0f, 0x30, // 1f: FLUSH_CMD: #GP
    0xb9, 0x20, 0x10, 0x01, 0xc0, 0x0f, 0x32,               // 2d: LS_CFG: #GP
    0xb9, 0xfe, 0x00, 0x00, 0x00, 0x0f, 0x32,               // 34: MTRRcap
    0x89, 0x04, 0x25, 0x50, 0x70, 0x00, 0x00,               // 3b: save it
    0x89, 0x14, 0x25, 0x54, 0x70, 0x00, 0x00,               // 42: and its high half
    0xb9, 0xff, 0x02, 0x00, 0x00, 0xb8, 0x06, 0x08, 0x00, 0x00, 0x31, 0xd2, 0x0f, 0x30, // 49: DEF_TYPE = WB|E
    0xb9, 0xff, 0x02, 0x00, 0x00, 0x0f, 0x32,               // 57: read it back
    0x89, 0x04, 0x25, 0x58, 0x70, 0x00, 0x00,               // 5e: save it
    0x89, 0x14, 0x25, 0x5c, 0x70, 0x00, 0x00,               // 65: and its high half
    0xb9, 0x50, 0x02, 0x00, 0x00, 0xb8, 0x06, 0x04, 0x07, 0x00, 0xba, 0x06, 0x04, 0x07, 0x00, 0x0f, 0x30, // 6c: fixed MTRR
    0xb9, 0x50, 0x02, 0x00, 0x00, 0x0f, 0x32,               // 7d: read it back
    0x89, 0x04, 0x25, 0x60, 0x70, 0x00, 0x00,               // 84: save it
    0x89, 0x14, 0x25, 0x64, 0x70, 0x00, 0x00,               // 8b: and its high half
    0xb9, 0x00, 0x02, 0x00, 0x00, 0xb8, 0x06, 0x00, 0x20, 0x00, 0x31, 0xd2, 0x0f, 0x30, // 92: variable base
    0xb9, 0x00, 0x02, 0x00, 0x00, 0x0f, 0x32,               // a0: read it back
    0x89, 0x04, 0x25, 0x68, 0x70, 0x00, 0x00,               // a7: save it
    0x89, 0x14, 0x25, 0x6c, 0x70, 0x00, 0x00,               // ae: and its high half
    0xb9, 0x01, 0x02, 0x00, 0x00, 0xb8, 0x00, 0x08, 0x20, 0x00, 0x31, 0xd2, 0x0f, 0x30, // b5: variable mask
    0xb9, 0x01, 0x02, 0x00, 0x00, 0x0f, 0x32,               // c3: read it back
    0x89, 0x04, 0x25, 0x70, 0x70, 0x00, 0x00,               // ca: save it
    0x89, 0x14, 0x25, 0x74, 0x70, 0x00, 0x00,               // d1: and its high half
    0xb9, 0x00, 0x02, 0x00, 0x00, 0x31, 0xc0, 0xba, 0x00, 0x00, 0x00, 0x80, 0x0f, 0x30, // d8: invalid base: #GP
    0xb9, 0x79, 0x01, 0x00, 0x00, 0x0f, 0x32,               // e6: MCG_CAP
    0x89, 0x04, 0x25, 0x10, 0x70, 0x00, 0x00,               // ed: save it
    0x89, 0x14, 0x25, 0x14, 0x70, 0x00, 0x00,               // f4: and its high half
    0xb9, 0x7a, 0x01, 0x00, 0x00, 0x0f, 0x32,               // fb: MCG_STATUS
    0x89, 0x04, 0x25, 0x18, 0x70, 0x00, 0x00,               // 102: save it
    0x89, 0x14, 0x25, 0x1c, 0x70, 0x00, 0x00,               // 109: and its high half
    0xb9, 0x77, 0x02, 0x00, 0x00, 0x0f, 0x32,               // 110: the PAT
    0x89, 0x04, 0x25, 0x20, 0x70, 0x00, 0x00,               // 117: save it
    0x89, 0x14, 0x25, 0x24, 0x70, 0x00, 0x00,               // 11e: and its high half
    0xb9, 0xff, 0x02, 0x00, 0x00, 0x31, 0xc0, 0x31, 0xd2, 0x0f, 0x30, // 125: MTRRs off
    0xb9, 0xff, 0x02, 0x00, 0x00, 0x0f, 0x32,               // 130: read DEF_TYPE back
    0x89, 0x04, 0x25, 0x78, 0x70, 0x00, 0x00,               // 137: save it
    0x89, 0x14, 0x25, 0x7c, 0x70, 0x00, 0x00,               // 13e: and its high half
    0xb8, 0x08, 0x00, 0x00, 0x80, 0x31, 0xc9, 0x0f, 0xa2,   // 145: CPUID 0x80000008
    0x89, 0x1c, 0x25, 0x28, 0x70, 0x00, 0x00,               // 14e: save EBX
    0xb8, 0x0a, 0x00, 0x00, 0x00, 0x31, 0xc9, 0x0f, 0xa2,   // 155: CPUID 0xA
    0x89, 0x04, 0x25, 0x2c, 0x70, 0x00, 0x00,               // 15e: save EAX
    0x31, 0xc0, 0x0f, 0xa2,                                 // 165: CPUID 0
    0x89, 0x04, 0x25, 0x30, 0x70, 0x00, 0x00,               // 169: save EAX
    0xb8, 0x01, 0x00, 0x00, 0x00, 0x0f, 0xa2,               // 170: CPUID 1
    0x89, 0x0c, 0x25, 0x34, 0x70, 0x00, 0x00,               // 177: save ECX
    0xc7, 0x04, 0x25, 0x38, 0x70, 0x00, 0x00, 0x4d, 0x53, 0x52, 0x21, // 17e: 'MSR!'
    0xfa,                                                   // 189: cli
    0xf4,                                                   // 18a: .dead: hlt
    0xeb, 0xfd,                                             // 18b: jmp .dead
    0x66, 0x89, 0x07,                                       // 18d: gate: mov word [rdi], ax
    0x66, 0xc7, 0x47, 0x02, 0x08, 0x00,                     // 190: selector 8
    0x66, 0xc7, 0x47, 0x04, 0x00, 0x8e,                     // 196: attributes
    0x48, 0xc1, 0xe8, 0x10,                                 // 19c: shr rax, 16
    0x66, 0x89, 0x47, 0x06,                                 // 1a0: mov word [rdi + 6], ax
    0x48, 0xc1, 0xe8, 0x10,                                 // 1a4: shr rax, 16
    0x89, 0x47, 0x08,                                       // 1a8: mov dword [rdi + 8], eax
    0xc7, 0x47, 0x0c, 0x00, 0x00, 0x00, 0x00,               // 1ab: zero base
    0xc3,                                                   // 1b2: ret
    0x50,                                                   // 1b3: gp: push rax
    0x8b, 0x04, 0x25, 0x00, 0x70, 0x00, 0x00,               // 1b4: count
    0x83, 0xe0, 0x07,                                       // 1bb: and 7
    0x89, 0x0c, 0x85, 0x40, 0x70, 0x00, 0x00,               // 1be: which MSR
    0xff, 0x04, 0x25, 0x00, 0x70, 0x00, 0x00,               // 1c5: increment count
    0x8b, 0x44, 0x24, 0x08,                                 // 1cc: error code
    0x09, 0x04, 0x25, 0x04, 0x70, 0x00, 0x00,               // 1d0: OR it in
    0x48, 0x83, 0x44, 0x24, 0x10, 0x02,                     // 1d7: past the instruction
    0x58,                                                   // 1dd: pop rax
    0x48, 0x83, 0xc4, 0x08,                                 // 1de: drop error code
    0x48, 0xcf,                                             // 1e2: iretq
    0xdf, 0x00,                                             // 1e4: idtr: dw 0xDF
    0x00, 0xa0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,         // dq 0xA000
];

/* What the guest leaves at `RESULTS`: the #GPs its handler took at +0, their
 * error codes ORed at +4; MCG_CAP, MCG_STATUS and the PAT at +0x10,
 * +0x18 and +0x20; CPUID 0x8000_0008's EBX, 0xA's EAX, 0's EAX and 1's ECX
 * at +0x28 on; 'MSR!' at +0x38 once done; and the MSR of each #GP, in turn,
 * at +0x40. */
const MSR_GPS: u64 = RESULTS;
const MSR_ERROR: u64 = RESULTS + 0x4;
const MSR_MCG_CAP: u64 = RESULTS + 0x10;
const MSR_MCG_STATUS: u64 = RESULTS + 0x18;
const MSR_PAT: u64 = RESULTS + 0x20;
const MSR_EXT8_EBX: u64 = RESULTS + 0x28;
const MSR_PMU_EAX: u64 = RESULTS + 0x2C;
const MSR_TOP: u64 = RESULTS + 0x30;
const MSR_LEAF1_ECX: u64 = RESULTS + 0x34;
const MSR_DONE: u64 = RESULTS + 0x38;
const MSR_REFUSALS: u64 = RESULTS + 0x40;
const MSR_MARK: u32 = u32::from_le_bytes(*b"MSR!");
/// The MSRs it is refused, in turn: VIRT_SPEC_CTRL, FLUSH_CMD, LS_CFG and
/// an invalid variable MTRR base with its top bit set.
const MSR_REFUSED: [u32; 4] = [0xC001_011F, 0x10B, 0xC001_1020, 0x200];
/// What it reads of MSRs, and writes: eleven and seven.
const MSR_READS: u64 = 11;
const MSR_WRITES: u64 = 7;
const MSR_CAP: u64 = RESULTS + 0x50;
const MSR_DEF: u64 = RESULTS + 0x58;
const MSR_FIXED: u64 = RESULTS + 0x60;
const MSR_BASE: u64 = RESULTS + 0x68;
const MSR_MASK: u64 = RESULTS + 0x70;
const MSR_OFF: u64 = RESULTS + 0x78;
const MSR_DEF_ON: u64 = 0x806;
const MSR_FIXED_VALUE: u64 = 0x0007_0406_0007_0406;
const MSR_BASE_VALUE: u64 = 0x200006;
const MSR_MASK_VALUE: u64 = 0x200800;
/// What a guest is not told of in 0x8000_0008's EBX: INVLPGB, which the
/// VMCB does not enable, and VIRT_SSBD, whose MSR nothing answers.
const MSR_NOT_OFFERED: u32 = (1 << 3) | (1 << 25);
/// The highest basic leaf a guest may be told of, and leaf 1's hypervisor
/// bit.
const MSR_BASIC_TOP: u32 = 0x16;
const MSR_HYPERVISOR: u32 = 1 << 31;
const MSR_BUDGET_MS: u64 = 10_000;

/// Run the msr guest: one CPU, through the run loop a Linux guest's go
/// through, where every MSR but the three segment bases stops it.
#[inline(never)]
fn run_msr(machine: &Arc<Machine>, out: &mut dyn Write) -> bool {
    let _ = writeln!(out, "hv: guest {} -- {}", MSR_NAME, MSR_ABOUT);
    let fail = |out: &mut dyn Write, why: &str| {
        let _ = writeln!(out, "hv: guest {} FAILED -- {}", MSR_NAME, why);
        false
    };
    let Some(doorbells) = Doorbells::new(1) else { return fail(out, "out of memory") };
    let (guest, mut cpus) = match LinuxGuest::new(machine, MEMORY, false, 1, Arc::new(doorbells), false, false) {
        Ok(made) => made,
        Err(e) => return fail(out, &alloc::format!("could not be made: {}", e)),
    };
    let Some(bsp) = cpus.first_mut() else { return fail(out, "no CPU") };
    if let Err(e) = one_cpu_board(guest.memory(), &mut *bsp, MSR_CODE) {
        return fail(out, &alloc::format!("could not be made: {}", e));
    }
    let start = time::boot_time_ns();
    let deadline = start.saturating_add(MSR_BUDGET_MS * kcore::consts::NS_PER_MS);
    let counts = guest.run(&mut *bsp, machine, deadline, &Quiet);
    drop(cpus);
    let ns = time::boot_time_ns().saturating_sub(start);
    let stopped = guest.take_stopped()
        .unwrap_or(Stopped { stop: GuestStop::Requested, cpu: 0, dump: String::new() });
    if let GuestStop::Refused(Refusal::NotOn(cpu)) = stopped.stop {
        let _ = writeln!(out, "hv: guest {} not run -- the extension is not on for cpu {}: hv on first", MSR_NAME, cpu);
        return false;
    }
    let host = guest.cpu_states().first().and_then(|&(_, h)| h);
    match host {
        Some(h) => { let _ = writeln!(out, "  ran on     cpu {}, {} us", h, ns / kcore::consts::NS_PER_US); }
        None => { let _ = writeln!(out, "  ran on     no cpu, {} us", ns / kcore::consts::NS_PER_US); }
    }
    let _ = writeln!(out, "  exits      {}, {} rdmsr, {} wrmsr, {} refused", counts.exits, counts.msr_read,
                     counts.msr_write, counts.msr_gp);
    let mut says = String::new();
    let _ = describe_stop(&stopped.stop, 1, MSR_BUDGET_MS, &mut says);
    let _ = writeln!(out, "  stopped    {}", says);

    match check_msr(guest.memory(), &stopped, &counts, &guest.msr_faults()) {
        Ok(checked) => {
            let _ = writeln!(out, "  checked    {}", checked);
            let _ = writeln!(out, "hv: guest {} ok", MSR_NAME);
            true
        }
        Err(why) => {
            let _ = writeln!(out, "hv: guest {} FAILED -- {}", MSR_NAME, why);
            let _ = writeln!(out, "  cpu {} as it stopped:", stopped.cpu);
            let _ = out.write_str(&stopped.dump);
            false
        }
    }
}

/// The msr guest's four refusals, in turn and each its own handler's, with
/// no error code; what it was answered; and what CPUID told it -- on either
/// backend, whose MSR exits both come to the same policy.
fn check_msr(m: &GuestMemory, stopped: &Stopped, counts: &Counts, faults: &[(u32, u64, bool)])
    -> core::result::Result<String, String>
{
    let unread = |e: hvarch::Error| alloc::format!("its results cannot be read: {}", e);
    if !matches!(stopped.stop, GuestStop::Halted { .. }) {
        return Err(String::from("it did not run to its halt"));
    }
    let done = m.read_obj::<u32>(MSR_DONE).map_err(unread)?;
    if done != MSR_MARK {
        return Err(alloc::format!("its mark is {:#x}", done));
    }
    let gps = m.read_obj::<u32>(MSR_GPS).map_err(unread)?;
    let error = m.read_obj::<u32>(MSR_ERROR).map_err(unread)?;
    let mut refused = [0u32; MSR_REFUSED.len()];
    for (i, r) in refused.iter_mut().enumerate() {
        *r = m.read_obj::<u32>(MSR_REFUSALS + 4 * i as u64).map_err(unread)?;
    }
    if gps as usize != MSR_REFUSED.len() || refused != MSR_REFUSED || error != 0 {
        return Err(alloc::format!("its #GPs were {}, at MSRs {:#x?}, their error codes ORed {:#x}: wanted \
                                   {:#x?} and 0", gps, refused, error, MSR_REFUSED));
    }
    let host_saw: alloc::vec::Vec<u32> = faults.iter().map(|&(msr, _, _)| msr).collect();
    if counts.msr_gp != MSR_REFUSED.len() as u64 || host_saw != MSR_REFUSED
        || counts.msr_read != MSR_READS || counts.msr_write != MSR_WRITES {
        return Err(alloc::format!("the host refused {} MSRs ({:#x?}) of {} reads and {} writes: wanted {:#x?} of {} \
                                   and {}", counts.msr_gp, host_saw, counts.msr_read, counts.msr_write, MSR_REFUSED,
                                  MSR_READS, MSR_WRITES));
    }
    let mcg_cap = m.read_obj::<u64>(MSR_MCG_CAP).map_err(unread)?;
    let mcg_status = m.read_obj::<u64>(MSR_MCG_STATUS).map_err(unread)?;
    let pat = m.read_obj::<u64>(MSR_PAT).map_err(unread)?;
    if mcg_cap != 0 || mcg_status != 0 || pat != crate::svm::PAT_RESET {
        return Err(alloc::format!("it read MCG_CAP {:#x}, MCG_STATUS {:#x} and the PAT {:#x}: wanted no banks, \
                                   nothing to report and {:#x}", mcg_cap, mcg_status, pat, crate::svm::PAT_RESET));
    }
    let cap = m.read_obj::<u64>(MSR_CAP).map_err(unread)?;
    let def = m.read_obj::<u64>(MSR_DEF).map_err(unread)?;
    let fixed = m.read_obj::<u64>(MSR_FIXED).map_err(unread)?;
    let base = m.read_obj::<u64>(MSR_BASE).map_err(unread)?;
    let mask = m.read_obj::<u64>(MSR_MASK).map_err(unread)?;
    let off = m.read_obj::<u64>(MSR_OFF).map_err(unread)?;
    if cap != 0x508 || def != MSR_DEF_ON || fixed != MSR_FIXED_VALUE || base != MSR_BASE_VALUE || mask != MSR_MASK_VALUE
        || off != 0
    {
        return Err(alloc::format!("MTRRs read back cap {:#x}, DEF {:#x}, fixed {:#x}, base {:#x}, mask {:#x}, off {:#x}",
                                  cap, def, fixed, base, mask, off));
    }
    let ext8_ebx = m.read_obj::<u32>(MSR_EXT8_EBX).map_err(unread)?;
    let pmu = m.read_obj::<u32>(MSR_PMU_EAX).map_err(unread)?;
    let top = m.read_obj::<u32>(MSR_TOP).map_err(unread)?;
    let leaf1_ecx = m.read_obj::<u32>(MSR_LEAF1_ECX).map_err(unread)?;
    if ext8_ebx & MSR_NOT_OFFERED != 0 || pmu != 0 || top > MSR_BASIC_TOP || leaf1_ecx & MSR_HYPERVISOR == 0 {
        return Err(alloc::format!("CPUID told it 0x8000_0008 EBX {:#x}, 0xA EAX {:#x}, a top of {:#x} and leaf 1 ECX \
                                   {:#x}: wanted none of {:#x}, no PMU, no higher than {:#x} and the hypervisor bit",
                                  ext8_ebx, pmu, top, leaf1_ecx, MSR_NOT_OFFERED, MSR_BASIC_TOP));
    }
    Ok(String::from("VIRT_SPEC_CTRL, FLUSH_CMD, LS_CFG and an invalid variable MTRR base each a #GP its own handler took; \
                     MTRRcap, DEF_TYPE and fixed and variable MTRRs read back after writing; MCG_CAP, MCG_STATUS and \
                     the PAT answered; CPUID offers no VIRT_SSBD, no INVLPGB and no PMU, and says a hypervisor is there"))
}

/* The guests' machine: 1 MiB of memory with a GDT, a TSS and a page table
 * in it, and code at 0x8000. The page table maps the first 2 MiB to
 * themselves -- the second of them has no memory behind it, which is what
 * the `fault` guest finds -- and 1 GiB to 1 GiB + 2 MiB to guest physical
 * 4 GiB, where the `hypercall` guest is given a page. */

const MEMORY: u64 = 1 * MIB;
const GDT: u64 = 0x1000;
const TSS: u64 = 0x1100;
const PML4: u64 = 0x2000;
const PDPT: u64 = 0x3000;
const PD_LOW: u64 = 0x4000;
const PD_HIGH: u64 = 0x5000;
/// Where a guest leaves what it found, for the check to read back.
const RESULTS: u64 = 0x7000;
const ENTRY: u64 = 0x8000;
const STACK: u64 = 0xF000;
/// Guest physical 4 GiB: past where a 32-bit address reaches.
const HIGH: u64 = 4 * GIB;
/// The guest-virtual address the page table maps there.
const HIGH_VIRTUAL: u64 = 1 * GIB;

/* Guest page-table entries: present and writable, and in a page directory
 * a 2 MiB page. */
const PTE_P_W: u64 = 0x3;
const PTE_LARGE: u64 = 0x80;

/* The GDT: null, 64-bit code at 0x08, data at 0x10, and the TSS at 0x18,
 * which a 64-bit TSS descriptor takes two entries for. */
const GDT_CODE64: u64 = 0x00AF_9B00_0000_FFFF;
const GDT_DATA: u64 = 0x00CF_9300_0000_FFFF;
const GDT_ENTRIES: u64 = 5;
const TSS_LIMIT: u64 = 0x67;
const TSS_BUSY_PRESENT: u64 = 0x8B;
/// An IDT with no entries: the first interrupt or exception the guest does
/// not have intercepted is a triple fault.
const NO_IDT: u16 = 0;

fn board(vm: &mut Vm, code: &[u8]) -> Result<()> {
    let m = vm.memory_mut();
    m.add(0, MEMORY)?;

    let tss_low = TSS_LIMIT | (TSS & 0xFF_FFFF) << 16 | TSS_BUSY_PRESENT << 40 | (TSS >> 24 & 0xFF) << 56;
    let tss_high = TSS >> 32;
    for (i, entry) in [0, GDT_CODE64, GDT_DATA, tss_low, tss_high].iter().enumerate() {
        m.write_obj(GDT + i as u64 * 8, entry)?;
    }
    m.write_obj(PML4, &(PDPT | PTE_P_W))?;
    m.write_obj(PDPT, &(PD_LOW | PTE_P_W))?;
    m.write_obj(PDPT + (HIGH_VIRTUAL >> 30) * 8, &(PD_HIGH | PTE_P_W))?;
    m.write_obj(PD_LOW, &(PTE_P_W | PTE_LARGE))?;
    m.write_obj(PD_HIGH, &(HIGH | PTE_P_W | PTE_LARGE))?;
    m.write(ENTRY, code)?;

    vm.vcpu_mut().long_mode(&LongMode {
        entry: ENTRY,
        stack: STACK,
        cr3: PML4,
        gdt: GDT,
        gdt_limit: (GDT_ENTRIES * 8 - 1) as u16,
        idt_limit: NO_IDT,
        code_selector: 0x08,
        data_selector: 0x10,
        tss_selector: 0x18,
        tss: TSS,
    });
    Ok(())
}

/// How a guest of this harness, let run for `budget_ms`, stopped, in a line.
fn describe(stop: &Stop, budget_ms: u64, out: &mut dyn Write) -> core::fmt::Result {
    match *stop {
        Stop::Halted { rip } => write!(out, "hlt at {:#x}", rip),
        Stop::Fault { gpa, error, rip } => {
            write!(out, "nested page fault at gpa {:#x}, error {:#x}, rip {:#x}", gpa, error, rip)
        }
        Stop::Shutdown { rip } => write!(out, "shutdown (triple fault) at {:#x}", rip),
        Stop::Exception { vector, error, rip } => match error {
            Some(code) => write!(out, "exception {} error {:#x} at {:#x}", vector, code, rip),
            None => write!(out, "exception {} at {:#x}", vector, rip),
        },
        Stop::MachineCheck { rip } => write!(out, "MACHINE CHECK while the guest ran, at {:#x}", rip),
        Stop::Budget => write!(out, "by the host, after {} ms", budget_ms),
        Stop::Refused(Refusal::Vmcb(rule)) => write!(out, "not entered -- the VMCB breaks a rule: {}", rule),
        Stop::Refused(Refusal::NotOn(cpu)) => write!(out, "not entered -- the extension went off for cpu {}", cpu),
        Stop::Refused(Refusal::FiveLevelPaging(cpu)) => write!(
            out, "not entered -- cpu {} translates with five levels, and a nested table of four would be walked as \
                  five", cpu),
        Stop::Refused(Refusal::Flush(cpu)) => write!(
            out, "not entered -- cpu {} would not drop what it had cached through the nested table (INVEPT)", cpu),
        Stop::Refused(Refusal::NotItsMemory) => write!(
            out, "not entered -- the CPU was handed memory other than its guest's"),
        Stop::Refused(Refusal::Controls { cpu, field, missing }) => write!(
            out, "not entered -- cpu {} will not take the {} controls {:#x}, which the host needs", cpu, field,
            missing),
        Stop::Refused(Refusal::Xstate { cpu, xcr0 }) => write!(
            out, "not entered -- cpu {} does not switch every component of the guest's XCR0, {:#x}", cpu, xcr0),
        Stop::SaveFailed(why) => write!(out, "saving after CPUID failed: {}", why),
        Stop::Invalid => write!(out, "the CPU refused the entry (VMEXIT_INVALID on AMD-V, a VM-entry failure on VT-x)"),
        Stop::Unexpected { exit, rip } => write!(out, "an exit with no answer here: {:?} at {:#x}", exit, rip),
    }
}

fn halted_at(r: &Run, rip: u64) -> core::result::Result<(), String> {
    match r.stop {
        Stop::Halted { rip: at } if at == rip => Ok(()),
        ref other => {
            let mut how = String::new();
            let _ = describe(other, r.budget_ms, &mut how);
            Err(alloc::format!("it did not stop at its hlt at {:#x}: {}", rip, how))
        }
    }
}

fn said(r: &Run, expected: &str) -> core::result::Result<(), String> {
    if r.said != expected {
        return Err(alloc::format!("it said \"{}\", not \"{}\"", r.said, expected));
    }
    Ok(())
}

fn read<T: kcore::pod::Pod>(vm: &Vm, gpa: u64) -> core::result::Result<T, String> {
    vm.memory().read_obj(gpa).map_err(|e| alloc::format!("guest memory at {:#x}: {}", gpa, e))
}

/* The guests. Each program is the output of `nasm -f bin` for `bits 64` and
 * `org 0x8000`, the source line beside the bytes it became. */

const EXITS_CODE: &[u8] = &[
    0xBA, 0xE9, 0x00, 0x00, 0x00,                   // mov edx, 0xe9       ; the debug port
    0xEC,                                           // in al, dx           ; which answers 0xe9
    0x88, 0x04, 0x25, 0x10, 0x70, 0x00, 0x00,       // mov [0x7010], al
    0x48, 0x8D, 0x35, 0x2C, 0x00, 0x00, 0x00,       // lea rsi, [rel msg]
    0xAC,                                           // .next: lodsb
    0x84, 0xC0,                                     // test al, al
    0x74, 0x03,                                     // jz .cpuid
    0xEE,                                           // out dx, al
    0xEB, 0xF8,                                     // jmp .next
    0xB8, 0x00, 0x53, 0x4F, 0x4E,                   // .cpuid: mov eax, 0x4e4f5300
    0x0F, 0xA2,                                     // cpuid
    0x89, 0x04, 0x25, 0x00, 0x70, 0x00, 0x00,       // mov [0x7000], eax
    0x89, 0x1C, 0x25, 0x04, 0x70, 0x00, 0x00,       // mov [0x7004], ebx
    0x89, 0x0C, 0x25, 0x08, 0x70, 0x00, 0x00,       // mov [0x7008], ecx
    0x89, 0x14, 0x25, 0x0C, 0x70, 0x00, 0x00,       // mov [0x700c], edx
    0xF4,                                           // hlt
    b'n', b'o', b's', b':', b' ', b'p', b'o', b'r', b't', b's', b' ', b'a', b'n', b'd', b' ',
    b'c', b'p', b'u', b'i', b'd', 0,                // msg
];
const EXITS_SAYS: &str = "nos: ports and cpuid";
const EXITS_HLT: u64 = ENTRY + 0x3F;
const EXITS_CPUID_AT: u64 = RESULTS;
const EXITS_IN_AT: u64 = RESULTS + 0x10;

fn build_exits(vm: &mut Vm) -> Result<()> {
    board(vm, EXITS_CODE)
}

/// Pause between the exit's emulation and the next entry. The exits guest
/// uses no stack or breakpoints after CPUID. Give it new values for three
/// registers that VT-x defers, then let it run on after the save.
fn check_save_after_exit(v: &mut Backend) -> vmstate::Result<()> {
    const RSP: u8 = 4;
    const STACK_AFTER: u64 = STACK - 16;
    const DR7_EXACT: u64 = 0x700; // LE and GE, every breakpoint disabled
    let rip = v.save().rip;
    v.set_gpr(RSP, STACK_AFTER);
    v.set_cr4(CR4_PAE, false);
    v.set_dr7(DR7_EXACT);
    let saved = v.save_regs()?;
    if saved.rip != rip || saved.gprs[usize::from(RSP)] != STACK_AFTER || saved.cr4 != CR4_PAE || saved.dr7 != DR7_EXACT {
        return Err(vmstate::Error("lost a deferred register write"));
    }
    Ok(())
}

fn check_exits(vm: &Vm, r: &Run) -> core::result::Result<String, String> {
    halted_at(r, EXITS_HLT)?;
    said(r, EXITS_SAYS)?;
    if r.port_in != 1 || r.cpuid != 1 {
        return Err(String::from("not one port read and one cpuid"));
    }
    let mut found = [0u8; 16];
    vm.memory().read(EXITS_CPUID_AT, &mut found).map_err(|e| alloc::format!("guest memory: {}", e))?;
    if &found != CPUID_ANSWER {
        return Err(alloc::format!("cpuid came back as {:02x?}", found));
    }
    let port: u8 = read(vm, EXITS_IN_AT)?;
    if port != DEBUG_PORT as u8 {
        return Err(alloc::format!("the port read came back as {:#x}", port));
    }
    Ok(String::from("the port answered 0xe9 and cpuid \"nos hypervisor\", and both came back out of guest memory"))
}


/* An 8250 brought up the way a driver does -- disable interrupts, set the
 * divisor behind DLAB, 8N1, the FIFO on, DTR/RTS/OUT2 -- then a line polled
 * out of LSR.THRE a byte at a time. It writes 0xA5 to the scratch register
 * and reads it back first, a presence test the emulated UART has to pass,
 * and leaves what it read for the check: it once read it into R8 and
 * nothing looked, so any scratch register passed. */
const UART_CODE: &[u8] = &[
    0x66, 0xBA, 0xF9, 0x03,                         // mov dx, 0x3f9      ; IER: no interrupts
    0x30, 0xC0,                                     // xor al, al
    0xEE,                                           // out dx, al
    0x66, 0xBA, 0xFB, 0x03,                         // mov dx, 0x3fb      ; LCR: the divisor latch
    0xB0, 0x80,                                     // mov al, 0x80
    0xEE,                                           // out dx, al
    0x66, 0xBA, 0xF8, 0x03,                         // mov dx, 0x3f8      ; divisor 1, 115200 baud
    0xB0, 0x01,                                     // mov al, 1
    0xEE,                                           // out dx, al
    0x66, 0xBA, 0xF9, 0x03,                         // mov dx, 0x3f9
    0x30, 0xC0,                                     // xor al, al
    0xEE,                                           // out dx, al
    0x66, 0xBA, 0xFB, 0x03,                         // mov dx, 0x3fb      ; LCR: 8N1, the latch closed
    0xB0, 0x03,                                     // mov al, 3
    0xEE,                                           // out dx, al
    0x66, 0xBA, 0xFA, 0x03,                         // mov dx, 0x3fa      ; FCR: the FIFO on and cleared
    0xB0, 0xC7,                                     // mov al, 0xc7
    0xEE,                                           // out dx, al
    0x66, 0xBA, 0xFC, 0x03,                         // mov dx, 0x3fc      ; MCR: DTR, RTS, OUT2
    0xB0, 0x0B,                                     // mov al, 0x0b
    0xEE,                                           // out dx, al
    0x66, 0xBA, 0xFF, 0x03,                         // mov dx, 0x3ff      ; the scratch register
    0xB0, 0xA5,                                     // mov al, 0xa5
    0xEE,                                           // out dx, al
    0xEC,                                           // in al, dx
    0x88, 0x04, 0x25, 0x00, 0x70, 0x00, 0x00,       // mov [0x7000], al   ; what it read back, for the check
    0x48, 0x8D, 0x35, 0x18, 0x00, 0x00, 0x00,       // lea rsi, [rel msg]
    0xAC,                                           // .next: lodsb
    0x84, 0xC0,                                     // test al, al
    0x74, 0x12,                                     // jz .done
    0x66, 0xBA, 0xFD, 0x03,                         // .wait: mov dx, 0x3fd ; LSR
    0x50,                                           // push rax
    0xEC,                                           // in al, dx
    0xA8, 0x20,                                     // test al, 0x20      ; THRE
    0x58,                                           // pop rax
    0x74, 0xF5,                                     // jz .wait
    0x66, 0xBA, 0xF8, 0x03,                         // mov dx, 0x3f8
    0xEE,                                           // out dx, al
    0xEB, 0xE9,                                     // jmp .next
    0xF4,                                           // .done: hlt
    b'n', b'o', b's', b':', b' ', b'h', b'e', b'l', b'l', b'o', b' ', b'f', b'r', b'o', b'm',
    b' ', b'a', b' ', b'g', b'u', b'e', b's', b't', b' ', b'o', b'v', b'e', b'r', b' ',
    b't', b't', b'y', b'S', b'0', 10, 0,                // msg
];
const UART_HLT: u64 = ENTRY + 0x5E;
const UART_SAYS: &str = "nos: hello from a guest over ttyS0\n";
/// What it wrote to the scratch register, and where it leaves what it read.
const UART_SCRATCH: u8 = 0xA5;
const UART_SCRATCH_AT: u64 = RESULTS;

fn build_uart(vm: &mut Vm) -> Result<()> {
    board(vm, UART_CODE)
}

fn check_uart(vm: &Vm, r: &Run) -> core::result::Result<String, String> {
    halted_at(r, UART_HLT)?;
    let scratch: u8 = read(vm, UART_SCRATCH_AT)?;
    if scratch != UART_SCRATCH {
        return Err(alloc::format!("its scratch register read back {:#x}, not the {:#x} written", scratch,
                                  UART_SCRATCH));
    }
    if r.serial != UART_SAYS {
        return Err(alloc::format!("the UART received {:?}", r.serial));
    }
    Ok(alloc::format!("the guest brought up the 8250, read its scratch register back, and sent {} bytes through it",
                      r.uart.written()))
}

const HYPERCALL_CODE: &[u8] = &[
    0x48, 0x8D, 0x35, 0x25, 0x01, 0x00, 0x00,       // lea rsi, [rel msg]
    0xBA, 0xE9, 0x00, 0x00, 0x00,                   // mov edx, 0xe9
    0xAC,                                           // .next: lodsb
    0x84, 0xC0,                                     // test al, al
    0x74, 0x03,                                     // jz .paged
    0xEE,                                           // out dx, al
    0xEB, 0xF8,                                     // jmp .next
    0xBF, 0x00, 0x00, 0x00, 0x40,                   // .paged: mov rdi, 0x40000000
    0x48, 0xB8, 0x68, 0x67, 0x69, 0x68, 0x20, 0x73, 0x6F, 0x6E, // mov rax, 0x6e6f732068696768
    0x48, 0x89, 0x07,                               // mov [rdi], rax
    0xB8, 0x01, 0x53, 0x4F, 0x4E,                   // mov eax, 0x4e4f5301 ; the hypercall
    0x48, 0x8B, 0x1F,                               // mov rbx, [rdi]      ; what 4 GiB gave back
    0x48, 0xB9, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, // mov rcx, 0x0101010101010101
    0x48, 0xBA, 0x02, 0x02, 0x02, 0x02, 0x02, 0x02, 0x02, 0x02, // mov rdx, 0x0202...
    0x48, 0xBE, 0x03, 0x03, 0x03, 0x03, 0x03, 0x03, 0x03, 0x03, // mov rsi, 0x0303...
    0x48, 0xBF, 0x04, 0x04, 0x04, 0x04, 0x04, 0x04, 0x04, 0x04, // mov rdi, 0x0404...
    0x48, 0xBD, 0x05, 0x05, 0x05, 0x05, 0x05, 0x05, 0x05, 0x05, // mov rbp, 0x0505...
    0x49, 0xB8, 0x08, 0x08, 0x08, 0x08, 0x08, 0x08, 0x08, 0x08, // mov r8, 0x0808...
    0x49, 0xB9, 0x09, 0x09, 0x09, 0x09, 0x09, 0x09, 0x09, 0x09, // mov r9, 0x0909...
    0x49, 0xBA, 0x0A, 0x0A, 0x0A, 0x0A, 0x0A, 0x0A, 0x0A, 0x0A, // mov r10, 0x0a0a...
    0x49, 0xBB, 0x0B, 0x0B, 0x0B, 0x0B, 0x0B, 0x0B, 0x0B, 0x0B, // mov r11, 0x0b0b...
    0x49, 0xBC, 0x0C, 0x0C, 0x0C, 0x0C, 0x0C, 0x0C, 0x0C, 0x0C, // mov r12, 0x0c0c...
    0x49, 0xBD, 0x0D, 0x0D, 0x0D, 0x0D, 0x0D, 0x0D, 0x0D, 0x0D, // mov r13, 0x0d0d...
    0x49, 0xBE, 0x0E, 0x0E, 0x0E, 0x0E, 0x0E, 0x0E, 0x0E, 0x0E, // mov r14, 0x0e0e...
    0x49, 0xBF, 0x0F, 0x0F, 0x0F, 0x0F, 0x0F, 0x0F, 0x0F, 0x0F, // mov r15, 0x0f0f...
    0x0F, 0x01, 0xD9,                               // vmmcall
    0x48, 0x89, 0x04, 0x25, 0x00, 0x70, 0x00, 0x00, // mov [0x7000], rax
    0x48, 0x89, 0x1C, 0x25, 0x08, 0x70, 0x00, 0x00, // mov [0x7008], rbx
    0x48, 0x89, 0x0C, 0x25, 0x10, 0x70, 0x00, 0x00, // mov [0x7010], rcx
    0x48, 0x89, 0x14, 0x25, 0x18, 0x70, 0x00, 0x00, // mov [0x7018], rdx
    0x48, 0x89, 0x34, 0x25, 0x20, 0x70, 0x00, 0x00, // mov [0x7020], rsi
    0x48, 0x89, 0x3C, 0x25, 0x28, 0x70, 0x00, 0x00, // mov [0x7028], rdi
    0x48, 0x89, 0x2C, 0x25, 0x30, 0x70, 0x00, 0x00, // mov [0x7030], rbp
    0x4C, 0x89, 0x04, 0x25, 0x38, 0x70, 0x00, 0x00, // mov [0x7038], r8
    0x4C, 0x89, 0x0C, 0x25, 0x40, 0x70, 0x00, 0x00, // mov [0x7040], r9
    0x4C, 0x89, 0x14, 0x25, 0x48, 0x70, 0x00, 0x00, // mov [0x7048], r10
    0x4C, 0x89, 0x1C, 0x25, 0x50, 0x70, 0x00, 0x00, // mov [0x7050], r11
    0x4C, 0x89, 0x24, 0x25, 0x58, 0x70, 0x00, 0x00, // mov [0x7058], r12
    0x4C, 0x89, 0x2C, 0x25, 0x60, 0x70, 0x00, 0x00, // mov [0x7060], r13
    0x4C, 0x89, 0x34, 0x25, 0x68, 0x70, 0x00, 0x00, // mov [0x7068], r14
    0x4C, 0x89, 0x3C, 0x25, 0x70, 0x70, 0x00, 0x00, // mov [0x7070], r15
    0xF4,                                           // hlt
    b'n', b'o', b's', b':', b' ', b'l', b'o', b'n', b'g', b' ', b'm', b'o', b'd', b'e', 0, // msg
];
const HYPERCALL_SAYS: &str = "nos: long mode";
const HYPERCALL_HLT: u64 = ENTRY + 0x12B;
/// What the guest writes at 1 GiB, which its page table sends to 4 GiB.
const HIGH_VALUE: u64 = 0x6E6F_7320_6869_6768;

/// AMD's hypercall opcode, `vmmcall`, as it sits in `HYPERCALL_CODE`; on
/// Intel the CPU has `vmcall` instead, and the AMD byte is an invalid opcode.
const VMMCALL: [u8; 3] = [0x0F, 0x01, 0xD9];
const VMCALL: [u8; 3] = [0x0F, 0x01, 0xC1];

fn build_hypercall(vm: &mut Vm) -> Result<()> {
    /* The one instruction whose encoding is the vendor's: patch the AMD
     * hypercall to Intel's where the guest runs under VT-x. Both are three
     * bytes, so nothing after it moves. */
    let mut code = alloc::vec::Vec::new();
    code.try_reserve_exact(HYPERCALL_CODE.len()).map_err(|_| hvarch::Error::NoMemory)?;
    code.extend_from_slice(HYPERCALL_CODE);
    if vm.is_vmx() {
        if let Some(at) = code.windows(3).position(|w| w == VMMCALL) {
            code[at..at + 3].copy_from_slice(&VMCALL);
        }
    }
    board(vm, &code)?;
    vm.memory_mut().add(HIGH, kcore::consts::PAGE_SIZE as u64)
}

fn check_hypercall(vm: &Vm, r: &Run) -> core::result::Result<String, String> {
    halted_at(r, HYPERCALL_HLT)?;
    said(r, HYPERCALL_SAYS)?;
    let high: u64 = read(vm, HIGH)?;
    if high != HIGH_VALUE {
        return Err(alloc::format!("guest physical 4 GiB holds {:#x}", high));
    }

    let sent = r.at_hypercall.ok_or_else(|| String::from("it made no hypercall"))?;
    let mut expected = [0u64; 15];
    expected[0] = HYPERCALL;
    expected[1] = HIGH_VALUE;
    /* RCX to RBP carry 0x01.. to 0x05.., R8 to R15 0x08.. to 0x0f.. */
    for (i, byte) in [1u64, 2, 3, 4, 5, 8, 9, 10, 11, 12, 13, 14, 15].iter().enumerate() {
        expected[i + 2] = byte * 0x0101_0101_0101_0101;
    }
    if sent != expected {
        return Err(alloc::format!("the registers at the hypercall were {:x?}", sent));
    }

    for i in 0..expected.len() {
        let got: u64 = read(vm, RESULTS + i as u64 * 8)?;
        if got != answer(i) {
            return Err(alloc::format!("register {} came back as {:#x}, not {:#x}", i, got, answer(i)));
        }
    }
    Ok(String::from("guest physical 4 GiB holds what it wrote; 15 registers went out at the hypercall and 15 answers came back"))
}

/* The null DS is for the report: loaded without an exit, it is in the state
 * a fault's report shows only if that state was read at the fault -- under
 * VT-x, whose EPT violation reads only what performing an access takes, by
 * `read_whole_state` after the run. */
const FAULT_CODE: &[u8] = &[
    0x31, 0xC0,                                     // xor eax, eax
    0x8E, 0xD8,                                     // mov ds, eax       ; a null DS, fine in 64-bit code
    0xBF, 0x00, 0xF0, 0x1F, 0x00,                   // mov edi, 0x1ff000 ; mapped by its page table, past its memory
    0xC6, 0x07, 0x5A,                               // mov byte [rdi], 0x5a
    0xF4,                                           // hlt
];
const FAULT_GPA: u64 = 0x1F_F000;
const FAULT_RIP: u64 = ENTRY + 9;

fn build_fault(vm: &mut Vm) -> Result<()> {
    board(vm, FAULT_CODE)
}

fn check_fault(vm: &Vm, r: &Run) -> core::result::Result<String, String> {
    use hvarch::x86::svm::vmcb::npf;
    match r.stop {
        Stop::Fault { gpa, error, rip } if gpa == FAULT_GPA && rip == FAULT_RIP => {
            if error & npf::WRITE == 0 || error & npf::PRESENT != 0 || error & npf::FINAL == 0 {
                return Err(alloc::format!("the fault was not a write to nothing: error {:#x}", error));
            }
            if !r.whole {
                return Err(String::from("its state could not be read whole after its fault: the VMCS is no longer \
                                         current on the CPU this runs on -- the task moved (hv run with no CPU)"));
            }
            let ds = vm.vcpu().save().ds.selector;
            if ds != 0 {
                return Err(alloc::format!(
                    "the state a report would show is not the guest's at its fault: DS {:#x}, where it had loaded a null one", ds));
            }
            Ok(String::from("stopped at the nested table, at the address and the instruction it was told to, its state read whole"))
        }
        _ => Err(String::from("it did not fault where it was told to")),
    }
}

/* AMD's FCH reset-status register, which Linux reads at this fixed address
 * on every Zen CPU (`print_s5_reset_status_mmio`) and takes all ones from as
 * "no such device". The guest maps the MMIO window's top 2 MiB to itself to
 * reach it. */
const ABSENT_CODE: &[u8] = &[
    0xBE, 0xC0, 0x03, 0xD8, 0xFE,                   // mov esi, 0xfed803c0
    0x8B, 0x06,                                     // mov eax, [rsi]        ; all ones
    0x89, 0x04, 0x25, 0x00, 0x70, 0x00, 0x00,       // mov [0x7000], eax
    0x8B, 0x86, 0x40, 0xFC, 0xFF, 0xFF,             // mov eax, [rsi - 0x3c0] ; the same page
    0x89, 0x04, 0x25, 0x04, 0x70, 0x00, 0x00,       // mov [0x7004], eax
    0xC6, 0x06, 0x00,                               // mov byte [rsi], 0     ; a write: stops here
    0xF4,                                           // hlt
];
const ABSENT_GPA: u64 = 0xFED8_03C0;
const ABSENT_WRITE_RIP: u64 = ENTRY + 0x1B;
/// The page directory for the guest's fourth gigabyte, and which of its 2 MiB
/// entries covers the register: (0xfed80000 - 3 GiB) / 2 MiB.
const PD_MMIO: u64 = 0x6000;
const MMIO_GIB: u64 = 3;
const ABSENT_PD_INDEX: u64 = (ABSENT_GPA - MMIO_GIB * GIB) >> 21;

fn build_absent(vm: &mut Vm) -> Result<()> {
    board(vm, ABSENT_CODE)?;
    let m = vm.memory_mut();
    m.write_obj(PDPT + MMIO_GIB * 8, &(PD_MMIO | PTE_P_W))?;
    m.write_obj(PD_MMIO + ABSENT_PD_INDEX * 8, &((ABSENT_GPA & !0x1F_FFFF) | PTE_P_W | PTE_LARGE))
}

fn check_absent(vm: &Vm, r: &Run) -> core::result::Result<String, String> {
    use hvarch::x86::svm::vmcb::npf;
    let first: u32 = read(vm, RESULTS)?;
    let second: u32 = read(vm, RESULTS + 4)?;
    if first != u32::MAX || second != u32::MAX {
        return Err(alloc::format!("the reads came back as {:#x} and {:#x}, not all ones", first, second));
    }
    if r.absent != 1 {
        return Err(alloc::format!("{} pages of all ones mapped, not one", r.absent));
    }
    match r.stop {
        Stop::Fault { gpa, error, rip } if gpa == ABSENT_GPA && rip == ABSENT_WRITE_RIP => {
            if error & npf::WRITE == 0 || error & npf::PRESENT == 0 {
                return Err(alloc::format!("the fault was not a write to the read-only page: error {:#x}", error));
            }
            Ok(String::from("both reads found all ones through one read-only page, and the write to it stopped the guest"))
        }
        _ => Err(String::from("the write to the absent device did not stop the guest where it was told to")),
    }
}

/* A device of 32 bytes of registers in the MMIO window, stored to and
 * loaded from by the forms of `mov` Linux's accessors are, the loads' values
 * put where the check reads them. Assembled by clang (AT&T source), shown
 * here in NASM's syntax as the others are. */
const MMIO_CODE: &[u8] = &[
    0xBE, 0x00, 0x00, 0xB0, 0xFE,                   // mov esi, 0xfeb00000
    0xC7, 0x06, 0x44, 0x33, 0x22, 0x11,             // mov dword [rsi], 0x11223344
    0xC6, 0x46, 0x04, 0x55,                         // mov byte [rsi+4], 0x55
    0x66, 0xC7, 0x46, 0x06, 0x77, 0x88,             // mov word [rsi+6], 0x8877
    0x48, 0xB8, 0xFF, 0xEE, 0xDD, 0xCC, 0xBB, 0xAA, 0x99, 0x88, // mov rax, 0x8899aabbccddeeff
    0x48, 0x89, 0x46, 0x08,                         // mov [rsi+8], rax
    0x48, 0xC7, 0x46, 0x10, 0xFE, 0xFF, 0xFF, 0xFF, // mov qword [rsi+16], -2
    0xB7, 0xA5,                                     // mov bh, 0xa5
    0x88, 0x7E, 0x18,                               // mov [rsi+24], bh
    0x41, 0xBB, 0x04, 0x03, 0x02, 0x01,             // mov r11d, 0x01020304
    0x44, 0x89, 0x5E, 0x1C,                         // mov [rsi+28], r11d
    0x44, 0x8B, 0x0E,                               // mov r9d, [rsi]
    0x0F, 0xB6, 0x4E, 0x04,                         // movzx ecx, byte [rsi+4]
    0x48, 0x0F, 0xBF, 0x56, 0x06,                   // movsx rdx, word [rsi+6]
    0x4C, 0x8B, 0x66, 0x08,                         // mov r12, [rsi+8]
    0x49, 0xC7, 0xC5, 0xFF, 0xFF, 0xFF, 0xFF,       // mov r13, -1
    0x66, 0x44, 0x8B, 0x6E, 0x06,                   // mov r13w, [rsi+6]
    0xB8, 0x78, 0x56, 0x34, 0x12,                   // mov eax, 0x12345678
    0x8A, 0x66, 0x18,                               // mov ah, [rsi+24]
    0x0F, 0xBE, 0x7E, 0x18,                         // movsx edi, byte [rsi+24]
    0x4C, 0x89, 0x0C, 0x25, 0x00, 0x70, 0x00, 0x00, // mov [0x7000], r9
    0x48, 0x89, 0x0C, 0x25, 0x08, 0x70, 0x00, 0x00, // mov [0x7008], rcx
    0x48, 0x89, 0x14, 0x25, 0x10, 0x70, 0x00, 0x00, // mov [0x7010], rdx
    0x4C, 0x89, 0x24, 0x25, 0x18, 0x70, 0x00, 0x00, // mov [0x7018], r12
    0x4C, 0x89, 0x2C, 0x25, 0x20, 0x70, 0x00, 0x00, // mov [0x7020], r13
    0x48, 0x89, 0x04, 0x25, 0x28, 0x70, 0x00, 0x00, // mov [0x7028], rax
    0x48, 0x89, 0x3C, 0x25, 0x30, 0x70, 0x00, 0x00, // mov [0x7030], rdi
    0xF4,                                           // hlt
];
/// The device's page, in the MMIO window, and how many bytes of registers
/// it has.
const MMIO_DEV: u64 = 0xFEB0_0000;
const MMIO_DEV_BYTES: usize = 32;
const PAGE: u64 = 4096;
const MMIO_HLT: u64 = ENTRY + 0x9A;
/// The 2 MiB entry of the fourth gigabyte's page directory that covers it.
const MMIO_PD_INDEX: u64 = (MMIO_DEV - MMIO_GIB * GIB) >> 21;
/// The accesses it makes: seven stores and seven loads.
const MMIO_ACCESSES: u32 = 14;
/// What its registers hold after the stores, byte by byte.
const MMIO_DEV_AFTER: [u8; MMIO_DEV_BYTES] = [
    0x44, 0x33, 0x22, 0x11, 0x55, 0x00, 0x77, 0x88,
    0xFF, 0xEE, 0xDD, 0xCC, 0xBB, 0xAA, 0x99, 0x88,
    0xFE, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF,
    0xA5, 0x00, 0x00, 0x00, 0x04, 0x03, 0x02, 0x01,
];
/// And the registers the loads left, in the order they are put in RAM:
/// R9 (a 32-bit load clears the top half), RCX (`movzx`), RDX (`movsx` of
/// a word), R12 (64 bits), R13 (a 16-bit load leaves the rest), RAX (AH),
/// RDI (`movsx` of a byte into 32 bits, and the top half cleared).
const MMIO_LOADED: [u64; 7] = [
    0x1122_3344,
    0x55,
    0xFFFF_FFFF_FFFF_8877,
    0x8899_AABB_CCDD_EEFF,
    0xFFFF_FFFF_FFFF_8877,
    0x1234_A578,
    0xFFFF_FFA5,
];

fn build_mmio(vm: &mut Vm) -> Result<()> {
    board(vm, MMIO_CODE)?;
    let m = vm.memory_mut();
    m.write_obj(PDPT + MMIO_GIB * 8, &(PD_MMIO | PTE_P_W))?;
    m.write_obj(PD_MMIO + MMIO_PD_INDEX * 8, &((MMIO_DEV & !0x1F_FFFF) | PTE_P_W | PTE_LARGE))
}

fn check_mmio(vm: &Vm, r: &Run) -> core::result::Result<String, String> {
    match r.stop {
        Stop::Halted { rip } if rip == MMIO_HLT => {}
        Stop::Fault { gpa, rip, .. } => {
            return Err(alloc::format!("the access of {:#x} at {:#x} was not performed", gpa, rip));
        }
        _ => return Err(String::from("it did not run to its halt")),
    }
    if r.mmio != MMIO_ACCESSES {
        return Err(alloc::format!("{} accesses performed, not {}", r.mmio, MMIO_ACCESSES));
    }
    if r.dev != MMIO_DEV_AFTER {
        return Err(alloc::format!("the device holds {:02x?}, not {:02x?}", r.dev, MMIO_DEV_AFTER));
    }
    for (i, want) in MMIO_LOADED.iter().enumerate() {
        let got: u64 = read(vm, RESULTS + 8 * i as u64)?;
        if got != *want {
            return Err(alloc::format!("load {} left {:#x}, not {:#x}", i, got, want));
        }
    }
    Ok(alloc::format!("{} stores and loads of every size decoded and performed, each value where it belonged",
                      MMIO_ACCESSES))
}

const TRIPLE_CODE: &[u8] = &[
    0xCC,                                           // int3 ; through an IDT with no entries
    0xF4,                                           // hlt
];

fn build_triple(vm: &mut Vm) -> Result<()> {
    board(vm, TRIPLE_CODE)
}

fn check_triple(_vm: &Vm, r: &Run) -> core::result::Result<String, String> {
    match r.stop {
        Stop::Shutdown { .. } => Ok(String::from("the guest's triple fault stopped the guest and nothing else")),
        _ => Err(String::from("it did not triple-fault")),
    }
}

fn build_refused(vm: &mut Vm) -> Result<()> {
    board(vm, SPIN_CODE)?;
    if vm.is_vmx() {
        /* VMX has no software pre-check to catch a CR0 combination -- it is
         * the CPU that refuses a guest, at entry, for invalid state. A
         * non-canonical guest RIP is such a state in a 64-bit guest: VM
         * entry fails and reports it, rather than running. */
        vm.vcpu_mut().save_mut().rip = 0x8000_0000_0000_0000;
    } else {
        /* Not-write-through without cache-disable: a combination the manual
         * lists among the ones `vmrun` refuses, caught by the software check
         * before the CPU ever sees the VMCB. */
        vm.vcpu_mut().save_mut().cr0 |= crate::svm::CR0_NW;
    }
    Ok(())
}

fn check_refused(vm: &Vm, r: &Run) -> core::result::Result<String, String> {
    if vm.is_vmx() {
        return match r.stop {
            Stop::Invalid => {
                let mut dump = String::new();
                let _ = vm.vcpu().dump(&mut dump);
                if !dump.contains("entry entry controls") || !dump.contains("entry proc controls")
                    || !dump.contains("entry vtpr") || !dump.contains("entry eptp")
                    || !dump.contains("entry sfmask")
                {
                    Err(String::from("the refused entry's VMCS controls were not kept for its dump"))
                } else {
                    Ok(String::from(
                        "the CPU refused the VMCS at entry for invalid guest state, its controls kept in the dump"))
                }
            }
            _ => Err(String::from("it was not refused for the state it breaks")),
        };
    }
    match r.stop {
        Stop::Refused(Refusal::Vmcb(rule)) if rule.contains("CR0.NW") && r.cpus.is_empty() => {
            Ok(String::from("the VMCB never reached the CPU, and the refusal named the rule"))
        }
        _ => Err(String::from("it was not refused for the rule it breaks")),
    }
}

const SPIN_CODE: &[u8] = &[
    0xFA,                                           // cli
    0xEB, 0xFE,                                     // jmp $
];

fn build_spin(vm: &mut Vm) -> Result<()> {
    board(vm, SPIN_CODE)
}

/* CR8 is the local APIC's task-priority register as 64-bit code reaches it,
 * and in root operation it is the host's: a guest let at the CPU's own could
 * set it to 15 and keep every interrupt but an NMI -- the host's tick, its
 * kick, the IPI a TLB shootdown waits for -- off that CPU for as long as it
 * liked, and after it had gone. VT-x has to be told to stop the guest there
 * (`Exit::Cr8`, answered from a shadow of the guest's own); AMD-V keeps the
 * shadow itself (`V_TPR`, under `V_INTR_MASKING`) and never stops. Either
 * way the guest has to read back what it wrote, and the CPU's own CR8 --
 * read by the host afterwards, on the CPU the guest ran on -- has to be what
 * it was. */
const TPR_CODE: &[u8] = &[
    0xB8, 0x0F, 0x00, 0x00, 0x00,                   // mov eax, 15
    0x44, 0x0F, 0x22, 0xC0,                         // mov cr8, rax
    0x44, 0x0F, 0x20, 0xC3,                         // mov rbx, cr8
    0x48, 0x89, 0x1C, 0x25, 0x00, 0x70, 0x00, 0x00, // mov [0x7000], rbx
    0xF4,                                           // hlt
];
const TPR_WRITTEN: u64 = 15;
const TPR_HLT: u64 = ENTRY + 0x15;
/// The host's own task priority, as this kernel's local APIC setup leaves
/// it: every interrupt let through.
const HOST_TPR: u64 = 0;

fn build_tpr(vm: &mut Vm) -> Result<()> {
    board(vm, TPR_CODE)
}

fn check_tpr(vm: &Vm, r: &Run) -> core::result::Result<String, String> {
    halted_at(r, TPR_HLT)?;
    /* The host's CR8 is read where this runs: the CPU the guest ran on, or
     * what it reads says nothing of the guest's run. */
    let here = kcore::cpu::id();
    if r.cpus != CpuSet::one(here as usize) {
        return Err(alloc::format!("it ran on cpus {:#x}, and the host's CR8 would be read on cpu {}", r.cpus, here));
    }
    let read: u64 = read(vm, RESULTS)?;
    if read != TPR_WRITTEN {
        return Err(alloc::format!("the guest read {} back from CR8, not the {} it wrote", read, TPR_WRITTEN));
    }
    let host = hvarch::x86::cpu::read_cr8();
    if host != HOST_TPR {
        return Err(alloc::format!(
            "the host's CR8 is {} after the guest's write, not {}: the write reached the CPU's own", host, HOST_TPR));
    }
    /* VT-x stops the guest at each `mov` and answers it from a shadow, but
     * where the guest has a virtual APIC: its VTPR is CR8 then, under the
     * TPR shadow, as AMD-V's V_TPR is. */
    let shadowed = vm.is_vmx() && !vm.vcpu().has_vapic();
    let stops = if shadowed { 2 } else { 0 };
    if r.cr8 != stops {
        return Err(alloc::format!("the guest was stopped at CR8 {} times, not {}", r.cr8, stops));
    }
    Ok(alloc::format!(
        "the guest wrote 15 to its CR8 and read it back, {}, and the host's CR8 is still {}",
        if shadowed {
            "stopped at each and answered from the shadow"
        } else if vm.is_vmx() {
            "the CPU keeping it in the virtual APIC's VTPR"
        } else {
            "the CPU keeping the shadow itself"
        },
        HOST_TPR))
}

fn check_spin(_vm: &Vm, r: &Run) -> core::result::Result<String, String> {
    match r.stop {
        Stop::Budget if r.host > 0 => Ok(alloc::format!(
            "the host's interrupts got through {} times with the guest's off, and the host stopped it", r.host)),
        Stop::Budget => Err(String::from("no host interrupt got through while it spun")),
        _ => Err(String::from("it stopped by itself")),
    }
}
