//! Fixed schedules for events that the randomized device targets exercise
//! separately, such as a timer started before the receiving host booted.

use std::sync::Arc;

use crate::devices::{pit, pm};
use crate::hyperv::{Vp, MSR_EOM, MSR_SCONTROL, MSR_SIMP, MSR_SINT0, MSR_STIMER0_CONFIG};
use crate::lapic::Lapic;
use crate::machine::Machine;
use crate::memory::GuestMemory;
use crate::run::{Host, LinuxGuest};
use crate::smp::Doorbells;
use crate::svm::Exit;
use crate::{time, vm, Vendor};

const SECOND: u64 = crate::consts::NS_PER_SEC;
const RAM: u64 = 128 << 20;

/// A periodic PIT with all its edges accounted for, then a move to a
/// younger host. The next edge and the phase must survive a second move.
fn pit_clock() {
    time::reset();
    let mut p = pit::Pit::new();
    p.write(pit::CONTROL, 0x34);
    for byte in 1193u16.to_le_bytes() {
        p.write(pit::CH0, byte);
    }
    time::advance(3600 * SECOND);
    // Only the last second of periodic edges is owed.
    for _ in 0..1000 {
        assert!(p.ch0_fire());
    }
    assert!(!p.ch0_fire());
    let at = time::peek();
    let left = p.next_ch0_edge_ns().unwrap() - at;
    assert!(left > 0 && left < 2_000_000);
    let saved = p.save(at);
    time::reset();
    let mut dest = pit::Pit::new();
    let now = time::peek();
    dest.restore(&saved, now).unwrap();
    dest.shift(SECOND);
    let resume = now + SECOND;
    assert_eq!(dest.next_ch0_edge_ns(), Some(resume + left));
    assert_eq!(dest.save(resume), saved);
    time::reach(resume + left - 1);
    assert!(!dest.ch0_fire());
    assert!(dest.ch0_fire());
    assert!(!dest.ch0_fire());
}

fn pm_clock() {
    let mut p = pm::Pm::new(0);
    let at = 3600 * SECOND + 123;
    p.write(pm::PM1_EVT, 2, 1, at);
    let saved = p.save(at);
    let mut dest = pm::Pm::new(SECOND);
    dest.restore(&saved, SECOND).unwrap();
    dest.shift(SECOND);
    for delta in [0, 1, 1000, 3 * SECOND] {
        for port in [pm::PM_TMR, pm::PM1_EVT] {
            assert_eq!(dest.read(port, 4, 2 * SECOND + delta), p.read(port, 4, at + delta));
        }
    }
    assert_eq!(dest.save(2 * SECOND), saved);
}

fn apic_clock() {
    let mut apic = Lapic::new(0, true, true);
    apic.wrmsr(0x832, 0x40, 0).unwrap();
    apic.wrmsr(0x838, 2_000_000_000, 0).unwrap();
    let at = 3 * SECOND + 1;
    let saved = apic.save(at);
    let mut dest = Lapic::new(0, true, true);
    dest.restore(&saved, SECOND).unwrap();
    dest.shift(SECOND);
    let resume = 2 * SECOND;
    assert_eq!(dest.save(resume), saved);
    for delta in [0, 1, 2, SECOND] {
        assert_eq!(dest.rdmsr(0x839, resume + delta).unwrap(), apic.rdmsr(0x839, at + delta).unwrap());
    }
}

/// Program the real VM creation path with a virtual clock first faster
/// than the synthetic host, then slower, including the Hyper-V overlays.
fn guest_clocks() {
    use crate::model::{Model, Request};
    use crate::place::Shape;
    time::reset();
    crate::x86::cpu::set_host(crate::x86::cpu::TILE_HOST);
    for hz in [2_600_000_000, 800_000_000] {
        let machine = Machine::new(Vendor::Vmx);
        let bells = Arc::new(Doorbells::new(2).unwrap());
        let (mut guest, mut cpus) = LinuxGuest::new_hyperv_on(&machine, RAM, false, 2, bells, None).unwrap();
        let req = Request { model: Some(Model::IvyBridge), tsc_hz: Some(hz), ..Default::default() };
        let shape = Shape::cores(2).with_cpu(req.resolve().unwrap());
        guest.configure_shape(shape, &mut cpus).unwrap();
        let (_, digest, rate, _) = guest.facts();
        assert_eq!(rate, hz);
        assert_eq!(digest, crate::policy::model_digest(shape));
        assert!(crate::run::clock_scale(shape, hz + 1).is_err());
    }
}

/// A two-CPU guest booted on its first CPU alone. Saving the unused
/// processor must give a state that can be restored before its first SIPI.
fn waiting_ap() {
    /* Host seeds with enough physical address bits for the machine. */
    for (vendor, seed) in [(Vendor::Svm, 0), (Vendor::Vmx, 3)] {
        crate::x86::cpu::set_host(seed);
        let machine = Machine::new(vendor);
        let make = || {
            let bells = Arc::new(Doorbells::new(2).unwrap());
            LinuxGuest::new(&machine, RAM, false, 2, bells, true, false).unwrap()
        };
        let (guest, mut cpus) = make();
        assert!(matches!(guest.cpu_states()[1].0, crate::run::Activity::WaitForSipi));
        let saved = cpus[1].backend_mut().save_regs().unwrap();
        let (_restored, mut dest) = make();
        let ap = dest[1].backend_mut();
        let vendor = LinuxGuest::vendor_of(&machine);
        let waiting = vmstate::Activity::WaitForSipi;
        crate::state::check(&saved).unwrap();
        crate::state::restore_cpu(ap, &saved, vendor, 1, waiting).unwrap();
        assert_eq!(ap.save_regs().unwrap(), saved);

        let mut old = vmstate::Regs { xcr0: saved.xcr0, xsave: saved.xsave.clone(), ..vmstate::Regs::zeroed() };
        assert!(crate::state::restore_cpu(ap, &old, vendor, 0, waiting).is_err());
        assert!(crate::state::restore_cpu(ap, &old, vendor, 1, vmstate::Activity::Running).is_err());
        let result = crate::state::restore_cpu(ap, &old, vendor, 1, waiting);
        assert_eq!(result.is_ok(), vendor == vmstate::Vendor::Svm);
        assert_eq!(ap.save_regs().unwrap(), saved);
        old.rip = 1;
        assert!(crate::state::restore_cpu(ap, &old, vendor, 1, waiting).is_err());
        ap.start_at_sipi(8);
        assert_eq!(ap.save().cs.base, 0x8000);
    }
}

/// A timer message is delivered once even if the interrupt is suppressed.
/// A disabled SynIC delays the message itself until it is enabled.
fn synic() {
    const MASK: u64 = 1 << 16;
    const POLL: u64 = 1 << 18;
    const VECTOR: u8 = 0x32;
    const SLOT: u64 = 0x1000 + 3 * 256;
    for flags in [0, MASK, POLL] {
        let mem = GuestMemory::with_size(0x10000);
        let mut apic = Lapic::new(0, true, false);
        let mut vp = Vp::default();
        assert_eq!(vp.read(MSR_SCONTROL), Some(0));
        vp.enable_synic();
        assert_eq!(vp.read(MSR_SCONTROL), Some(1));
        assert_eq!(vp.write(MSR_SCONTROL, 0, 0, &mem), Some(true));
        let message = || {
            let mut word = [0; 4];
            mem.read(SLOT, &mut word).unwrap();
            u32::from_le_bytes(word)
        };
        for (msr, v) in [(MSR_SIMP, 0x1001), (MSR_SINT0 + 3, u64::from(VECTOR) | flags),
                         (MSR_STIMER0_CONFIG, 1 | (3 << 16)), (MSR_STIMER0_CONFIG + 1, 100)] {
            assert_eq!(vp.write(msr, v, 0, &mem), Some(true));
        }
        vp.poll(100, &mut apic, &mem);
        assert_eq!(message(), 0);
        assert!(!apic.requested(VECTOR));
        assert_eq!(vp.write(MSR_SCONTROL, 1, 101, &mem), Some(true));
        vp.poll(101, &mut apic, &mem);
        assert_eq!(message(), 0x8000_0010);
        assert_eq!(apic.requested(VECTOR), flags == 0);
        assert_eq!(vp.read(MSR_STIMER0_CONFIG).unwrap() & 1, 0);
        mem.write(SLOT, &[0; 4]).unwrap();
        assert_eq!(vp.write(MSR_EOM, 0, 102, &mem), Some(true));
        vp.poll(102, &mut apic, &mem);
        assert_eq!(message(), 0);
    }
}

/// Check SynIC on entry to CloudHv, before any guest write to SCONTROL.
/// Program a direct one-shot for 1 ms after the reference clock's epoch
/// and halt with no other timer. The 10 ms idle cap must not decide the wake.
fn halted_timer() {
    for due_at_halt in [false, true] {
        halt_once(due_at_halt);
    }

    let mailbox = crate::smp::Mailbox::new();
    assert!(mailbox.take().is_empty());
    mailbox.post_sipi(0x10);
    mailbox.post_init();
    mailbox.post_sipi(0x20);
    mailbox.post_nmi();
    let mail = mailbox.take();
    assert!(mail.init && mail.nmi && mail.sipi == Some(0x20));
    assert!(mailbox.take().is_empty());

    let bell = crate::smp::Doorbell::new(0).unwrap();
    bell.signal();
    assert!(bell.poll(1000));
    assert!(!bell.take_rung());
}

fn halt_once(due_at_halt: bool) {
    struct Quiet;
    impl Host for Quiet {
        fn output(&self, _: u8) {}
        fn input(&self, _: bool) -> Option<u8> { None }
        fn stop_requested(&self) -> bool { false }
    }
    struct Program(u8, bool);
    impl vm::Guest for Program {
        fn next(&mut self, _: usize, v: &mut vm::Backend, _: &GuestMemory) -> Option<vm::Next> {
            v.take_event();
            self.0 += 1;
            let (msr, value) = match self.0 {
                1 => {
                    v.regs_mut().rcx = u64::from(MSR_SCONTROL);
                    v.save_mut().rax = 0;
                    return Some(vm::Next::Exit(Exit::Msr { write: false }));
                }
                2 => {
                    assert_eq!((v.regs().rdx, v.save().rax), (0, 1));
                    (0x80F, 0x1FF)
                }
                3 => (MSR_STIMER0_CONFIG, 1 | (0x32 << 4) | (1 << 12)),
                4 => (MSR_STIMER0_CONFIG + 1, 10_000),
                5 => {
                    v.save_mut().rflags |= 1 << 9;
                    if self.1 {
                        // Expire inside the last entry. The first look
                        // after HLT must rearm kicks without sleeping.
                        time::advance(1_100_000);
                    }
                    return Some(vm::Next::Exit(Exit::Hlt));
                }
                _ => return None,
            };
            v.regs_mut().rcx = u64::from(msr);
            v.regs_mut().rdx = 0;
            v.save_mut().rax = value;
            if msr >= MSR_STIMER0_CONFIG {
                // Force the scripted backend to offer both timer writes.
                while !crate::cpu::fast_turn(value, v.save().rip) {
                    v.save_mut().rip += 1;
                }
            }
            Some(vm::Next::Exit(Exit::Msr { write: true }))
        }
    }
    time::reset();
    crate::x86::cpu::set_host(0);
    let machine = Machine::new(Vendor::Svm);
    let bells = Arc::new(Doorbells::new(1).unwrap());
    let (guest, mut cpus) = LinuxGuest::new_hyperv_on(&machine, RAM, false, 1, bells, None).unwrap();
    vm::set_vcpu(0);
    vm::set_guest(Some(Box::new(Program(0, due_at_halt))));
    let start = time::peek();
    let counts = guest.run(&mut cpus[0], &machine, start + SECOND, &Quiet);
    vm::set_guest(None);
    assert_eq!(counts.stimer_fast, 2);
    assert_eq!(cpus[0].backend_mut().taken, [vm::Event::Interrupt(0x32)]);
    if due_at_halt {
        assert_eq!(counts.sleeps, 0);
    } else {
        assert!((990_000..=1_010_000).contains(&counts.slept_ns), "slept {} ns", counts.slept_ns);
    }
}

fn timer_writes() {
    let mut vp = Vp::default();
    let cfg = MSR_STIMER0_CONFIG;
    let count = cfg + 1;
    let direct = 1 | (0x32 << 4) | (1 << 12);
    assert_eq!(vp.fast_timer(cfg, 1 | (1 << 12), 10), None);
    assert_eq!(vp.read(cfg), Some(0));
    assert_eq!(vp.fast_timer(cfg, direct, 10), Some(None));
    assert_eq!(vp.fast_timer(count, 100, 10), Some(Some(100)));
    assert_eq!(vp.fast_timer(count, 20, 20), None);
    assert_eq!(vp.read(count), Some(100));
    assert_eq!(vp.fast_timer(cfg, direct | 2, 20), None);
    assert_eq!(vp.read(cfg), Some(direct));
    assert_eq!(vp.fast_timer(cfg + 2, direct, 100), None);
    assert_eq!(vp.read(cfg + 2), Some(0));
    assert_eq!(vp.fast_timer(count, 0, 100), None);
    assert_eq!(vp.read(count), Some(100));
    let mut msg = Vp::default();
    assert_eq!(msg.fast_timer(cfg, 8 | (3 << 16), 10), Some(None));
    assert_eq!(msg.fast_timer(count, 200, 10), Some(Some(200)));
    assert_eq!(msg.fast_timer(count, 0, 11), Some(None));
    assert_eq!(msg.read(cfg), Some(8 | (3 << 16)));
}

pub fn check(only: &[String]) {
    for (target, run) in [("pit", pit_clock as fn()), ("pm", pm_clock), ("lapic", apic_clock),
                          ("vmstate", waiting_ap), ("hyperv", guest_clocks), ("hyperv", synic), ("hyperv", timer_writes),
                          ("platform", halted_timer),
                          ("place", crate::placemodel::dense_host), ("switch", crate::guestnet::full_switch)] {
        if only.is_empty() || only.iter().any(|t| t == target) {
            run();
        }
    }
}
