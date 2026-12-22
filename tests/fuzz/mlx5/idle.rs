//! The real polling and notification state without a NIC.
#[path = "../../../src/crates/drivers/net/mlx5/src/idle.rs"]
mod idle;
use idle::{Arm, Poll, cq_doorbell};

#[test]
fn burst_gaps_tx_retirement_and_fallback() {
    let mut p = Poll::default();
    for _ in 0..15 { assert!(!p.parked(true, 0, false)); }
    assert!(p.parked(true, 0, false));
    assert!(!p.parked(true, 1, false));
    for _ in 0..64 { assert!(!p.parked(true, 1, true)); }
    for _ in 0..15 { assert!(!p.parked(true, 1, false)); }
    assert!(p.parked(true, 1, false));
    assert!(!p.parked(true, 2, false));
    for _ in 0..256 { assert!(!p.parked(false, 2, false)); }
    for _ in 0..512 { p.parked(true, u64::MAX, false); }
    assert!(p.parked(true, u64::MAX, false));
    assert!(!p.parked(true, 0, false));
}

#[test]
fn one_arm_until_a_matching_event_and_sequence_wrap() {
    let state = Arm::default();
    assert!(!state.fired());
    for seq in 0..12 {
        let ci = u32::MAX.wrapping_add(seq);
        let word = state.claim(ci).unwrap();
        assert_eq!(word >> 28, seq % 4);
        assert_eq!(word & 0x0fff_ffff, ci & 0xff_ffff);
        for _ in 0..8 { assert_eq!(state.claim(ci), None); }
        assert!(state.fired());
        assert!(!state.fired());
    }
}

#[test]
fn command_sequence_and_consumer_precede_queue_number() {
    let state = Arm::default();
    assert_eq!(state.claim(42), Some(42));
    assert!(state.fired());
    let word = state.claim(0xfe01_2345).unwrap();
    assert_eq!(word.to_be_bytes(), [0x10, 0x01, 0x23, 0x45]);
    assert_eq!(cq_doorbell(word, 0xabcd12).to_ne_bytes(), [0x10, 0x01, 0x23, 0x45, 0, 0xab, 0xcd, 0x12]);
}

// Include the driver with a latched event and a single mock MSI-X slot.
// Capturing the registered handler exercises the same routing as PCI.
extern crate alloc;
extern crate self as kcore;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::Arc;
mod time { pub use std::time::Duration; }
const POLL: time::Duration = time::Duration::from_micros(125);
mod task { pub fn sleep(_: std::time::Duration) { panic!("unexpected timer poll") } }
mod once { pub type Once<T> = std::sync::OnceLock<T>; }
mod sync {
    use super::*;
    pub struct Event(AtomicBool);
    impl Event {
        pub fn new() -> Option<Self> { Some(Self(AtomicBool::new(false))) }
        pub fn signal(&self) { self.0.store(true, Relaxed); }
        pub fn wait_for(&self, _: time::Duration) -> bool {
            let fired = self.0.swap(false, Relaxed);
            SIGNAL.with(|value| value.set(fired));
            fired
        }
    }
}
mod msix {
    use super::*;
    pub struct MsixTable(&'static AtomicBool);
    pub struct MsixInterrupt;
    impl MsixTable {
        pub fn new(dev: &&'static AtomicBool) -> Option<Self> { Some(Self(dev)) }
        pub fn table_size(&self) -> u16 { 1 }
        pub fn is_ready(&self) -> bool { self.0.load(Relaxed) }
        pub fn mask(&self, i: u16) { assert_eq!(i, 0); self.0.store(false, Relaxed); }
    }
    impl MsixInterrupt {
        pub fn register_for(_: &MsixTable, i: u16, port: &'static Port, f: fn(&'static Port)) -> Option<Self> {
            assert_eq!(i,0);
            port.handler.set(f).unwrap();
            Some(Self)
        }
        pub fn vector(&self) -> u8 { 0x41 }
    }
}
mod eth {
    pub struct Rx(pub u32);
    impl Rx { pub fn cq_number(&self) -> u32 { self.0 } }
}
mod stats { pub struct RxStats; }
mod layout { pub mod rss { pub const LANES: usize = 4; } }
#[path = "../../../src/crates/drivers/net/mlx5/src/irq.rs"]
mod irq;
struct Port {
    stopped: AtomicBool,
    notify: irq::Notify,
    handler: once::Once<fn(&'static Port)>,
    dev: &'static AtomicBool,
}
fn port(msix: bool) -> &'static Port {
    let p = Port {
        stopped: AtomicBool::new(false), handler: once::Once::new(),
        dev: Box::leak(Box::new(AtomicBool::new(msix))),
        notify: irq::Notify::new(&[eth::Rx(42), eth::Rx(82)], &Arc::new(stats::RxStats)),
    };
    Box::leak(Box::new(p))
}
thread_local! { static SIGNAL: std::cell::Cell<bool> = const { std::cell::Cell::new(false) }; }
fn take(irq: &irq::Lane) -> bool {
    irq.wait(true);
    SIGNAL.with(|value| value.get())
}

#[test]
fn second_function_wakes_its_own_eq_then_the_shared_data_worker() {
    let (a,b) = (port(true),port(true));
    assert_eq!(a.notify.attach(a,a),Some(0x41));
    assert_eq!(b.notify.attach(b,a),Some(0x41));
    assert_eq!(b.notify.vector(),Some(0x41));
    assert_eq!(b.notify.arm[1].claim(99),Some(99));
    b.notify.arms.fetch_add(1,Relaxed);
    b.notify.eq_pending.store(false,Relaxed);
    let isr = b.handler.get().unwrap();
    isr(b);
    assert!(b.notify.eq_pending.load(Relaxed));
    assert!(!take(&a.notify.workers[0]));
    assert!(take(&b.notify.workers[0]));
    b.notify.complete(42);
    b.notify.complete(1234);
    assert!(!take(a.notify.lane(1)));
    b.notify.complete(82);
    assert!(take(a.notify.lane(1)));
    assert!(!take(&b.notify.workers[1]));
    assert_eq!(b.notify.arm[1].claim(101),Some(0x10000065));
    assert_eq!(a.notify.arm[1].claim(101),Some(101));
    assert_eq!(Arc::strong_count(&b.notify.rx),1);
    b.stopped.store(true,Relaxed);
    b.notify.stop();
    isr(b);
    assert!(!b.dev.load(Relaxed));
    assert_eq!(b.notify.interrupts.load(Relaxed),1);
}

#[test]
fn cold_tx_signal_before_wait_is_retained_and_coalesced() {
    let a=port(true);
    a.notify.attach(a,a).unwrap();
    let w=a.notify.lane(1);
    a.notify.posted(1);
    assert!(!take(w));
    w.parked.store(true,Relaxed);
    a.notify.posted(1);
    a.notify.posted(1);
    assert!(take(w));
    assert!(!take(w));
    assert_eq!(w.sleeps.load(Relaxed),3);
}

#[test]
fn msix_unavailable_keeps_timer_policy() {
    let p=port(false);
    assert_eq!(p.notify.attach(p,p),None);
    assert!(!p.notify.enabled.load(Relaxed));
    assert_eq!(p.notify.vector(),None);
    assert!(p.handler.get().is_none());
}
