//! Exercise the real port publication order without a PCI device.
extern crate alloc;
extern crate self as kcore;
extern crate self as net;
extern crate self as ffi;

use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, Ordering};

macro_rules! say {
    ($($arg:tt)*) => { let _ = format_args!($($arg)*); };
}
macro_rules! alarm {
    ($($arg:tt)*) => { say!($($arg)*); };
}

#[path = "../../../src/crates/drivers/net/mlx5/src/start.rs"]
mod start;

#[derive(Default)]
struct Boot {
    no_task: bool,
    no_slot: bool,
    calls: Vec<&'static str>,
    pending: Option<(extern "C" fn(*mut u8), *mut u8)>,
}

thread_local! {
    static BOOT: RefCell<Boot> = RefCell::new(Boot::default());
}

fn note(step: &'static str) {
    BOOT.with_borrow_mut(|b| b.calls.push(step));
}

mod pci {
    #[derive(Copy, Clone)]
    pub struct PciDevice;
    pub struct PciIo;
    impl PciIo {
        pub fn new(_: PciDevice) -> Result<Self, ()> { Ok(Self) }
    }
}

mod hca {
    use crate::pci::PciIo;
    pub struct Hca;
    pub fn open(_: &mut PciIo) -> Result<Hca, ()> { Ok(Hca) }
    pub fn close(_: Hca, _: &mut PciIo) { crate::note("close HCA"); }
}

mod eth {
    use crate::{hca::Hca, pci::PciIo};
    pub struct Diag { pub cq_node: usize }
    pub struct Events { pub link: bool, pub diag: Diag }
    pub struct Eth { pub mac: u8, pub tx: u8, pub rx: Vec<u8>, pub events: Events }
    pub fn open(_: &mut Hca, _: &mut PciIo, _: bool) -> Result<Eth, ()> {
        Ok(Eth { mac: 1, tx: 2, rx: vec![3], events: Events { link: true, diag: Diag { cq_node: 1 } } })
    }
    pub fn close(_: Eth, _: &mut Hca, _: &mut PciIo) { crate::note("close rings"); }
    pub use core::convert::identity as Mac;
}

// Use the kernel wrapper too. Boot cannot join a worker or put its
// handle twice. Its trampoline may run only after registration returns.
#[allow(dead_code)]
#[path = "../../../src/crates/base/kcore/src/task.rs"]
mod worker;

mod cpu {
    pub struct CpuSet(pub [u64; 4]);
    pub fn id() -> u32 { 0 }
}
mod time {
    pub struct Duration(u64);
    impl Duration {
        pub fn from_millis(ms: u64) -> Self { Self(ms.saturating_mul(1_000_000)) }
        pub fn as_nanos(&self) -> u64 { self.0 }
    }
}
mod task {
    pub use crate::worker::spawn_with;
    include!("../../../src/crates/base/ffi/src/task.rs");
}

#[no_mangle]
extern "C" fn kernel_task_spawn(
    _name: *const u8, _len: usize, entry: extern "C" fn(*mut u8), ctx: *mut u8,
) -> usize {
    note("spawn");
    BOOT.with_borrow_mut(|b| {
        if b.no_task {
            return 0;
        }
        b.pending = Some((entry, ctx));
        1
    })
}

#[no_mangle]
extern "C" fn kernel_task_spawn_near(
    _: *const u8, _: usize, _: extern "C" fn(*mut u8), _: *mut u8, _: u32,
) -> usize {
    note("unexpected placement");
    0
}

#[no_mangle]
extern "C" fn kernel_task_spawn_on(
    _: *const u8, _: usize, _: extern "C" fn(*mut u8), _: *mut u8, _: *const u64,
) -> usize {
    note("unexpected affinity");
    0
}

#[no_mangle]
extern "C" fn kernel_task_put(handle: usize) {
    note(if handle == 1 { "put" } else { "bad handle" });
}

#[no_mangle]
extern "C" fn kernel_task_wait(_: usize) { note("unexpected join"); }

mod sync { pub use std::sync::Mutex as TryLock; }
mod device { pub const ETH_NAME_MAX: usize = 8; }
fn free_eth_name(_: &mut [u8]) -> Option<&str> { Some("eth0") }
fn poll_slot(slot: usize) {
    note(if slot == 3 { "worker" } else { "wrong slot" });
}

struct Control { hca: hca::Hca, pci: pci::PciIo, events: eth::Events }
struct Port { control: sync::TryLock<Control>, dev: pci::PciDevice, stopped: AtomicBool, rx_node: usize, lanes: usize,
    tx_checksum: AtomicBool, rx_checksum: AtomicBool,
    tx_offloaded: std::sync::atomic::AtomicUsize, rx_verified: std::sync::atomic::AtomicUsize }
impl Port {
    fn quiesce(&self) {
        self.stopped.store(true, Ordering::Release);
        note("quiesce");
    }
}

fn register_lanes(name: &str, mac: u8, port: &'static Port, tx: u8, rx: Vec<u8>) -> Option<()> {
    assert_eq!((name, mac, tx, rx), ("eth0", 1, 2, vec![3]));
    assert_eq!(port.lanes, 1);
    assert!(!port.tx_checksum.load(Ordering::Relaxed) && !port.rx_checksum.load(Ordering::Relaxed));
    assert_eq!(port.tx_offloaded.load(Ordering::Relaxed), 0);
    assert_eq!(port.rx_verified.load(Ordering::Relaxed), 0);
    assert_eq!(port.rx_node, 1);
    let state = port.control.lock().unwrap();
    let _ = (&state.hca, &state.pci, &port.dev);
    assert!(state.events.link && !port.stopped.load(Ordering::Acquire));
    note("register");
    BOOT.with_borrow(|b| (!b.no_slot).then_some(()))
}

fn probe(no_task: bool, no_slot: bool, expected: &[&str]) {
    BOOT.with_borrow_mut(|b| *b = Boot { no_task, no_slot, ..Boot::default() });
    let port = start::open(pci::PciDevice, 3, false);
    assert_eq!(port.is_some(), !no_task && !no_slot);
    if let Some((entry, ctx)) = BOOT.with_borrow_mut(|b| b.pending.take()) {
        entry(ctx);
    }
    BOOT.with_borrow(|b| assert_eq!(b.calls, expected));
}

#[test]
fn no_task_leaves_the_name_free() {
    probe(true, false, &["spawn", "close rings", "close HCA"]);
}

#[test]
fn refused_registration_stops_dma() {
    probe(false, true, &["spawn", "put", "register", "quiesce", "worker"]);
}

#[test]
fn registration_is_last() {
    probe(false, false, &["spawn", "put", "register", "worker"]);
}
