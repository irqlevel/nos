#![allow(dead_code)]
#[path = "../../../src/crates/drivers/net/ixgbe/src/regs.rs"]
mod regs;
#[path = "../../../src/crates/drivers/net/ixgbe/src/sfp.rs"]
mod sfp;
use regs::*;
use std::cell::{Cell, RefCell};

#[derive(Default)]
struct Port {
    regs: RefCell<std::collections::BTreeMap<usize, u32>>,
    writes: RefCell<Vec<(usize, u32)>>,
    waited: Cell<u64>,
}

impl Port {
    fn new(init: &[(usize, u32)]) -> Self {
        let port = Port::default();
        port.regs.borrow_mut().extend(init.iter().copied());
        port
    }
}

impl sfp::Registers for Port {
    fn read(&self, reg: usize) -> u32 {
        assert!(reg < 128 * 1024);
        self.regs.borrow().get(&reg).copied().unwrap_or(0)
    }
    fn write(&self, reg: usize, value: u32) {
        self.writes.borrow_mut().push((reg, value));
        self.regs.borrow_mut().insert(reg, value);
    }
    fn delay_us(&self, us: u64) { self.waited.set(self.waited.get() + us); }
}

#[test]
fn pf_allowlist() {
    assert_eq!(Mac::identify(0x8086, 0x10fb), Some(Mac::I82599));
    assert_eq!(Mac::identify(0x8086, 0x15ac), Some(Mac::X552));
    assert_eq!(Mac::identify(0x8086, 0x10ed), None); // VF
    assert_eq!(Mac::identify(0x8086, 0x1521), None); // I350
    assert_eq!(Mac::identify(0x1234, 0x10fb), None);
}

#[test]
fn no_reprogramming_live_managed_or_non_sfi_link() {
    for init in [
        vec![(0x42a4, 1 << 30), (0x42a8, 0x20000)],
        vec![(0x10148, 4), (0x5820, 0x20000), (0x42a8, 0x20000)],
        vec![(0x42a8, 0x10000)],
    ] {
        let port = Port::new(&init);
        sfp::start(&port);
        assert!(port.writes.borrow().is_empty());
        assert_eq!(port.waited.get(), 0);
    }
}

#[test]
fn reenable_dac_after_d3_preserving_tuning() {
    let port = Port::new(&[(0x42a8, 0x50020005), (0x20, 0x2028), (0x42a0, 0x8400000a),
        (0x42b0, 0x10000), (0x10148, 4), (0x5820, 0x20000), (0x10150, 1 << 29)]);
    assert!(sfp::start(&port));
    assert_eq!(*port.writes.borrow(), [(0x42a8, 0x20005), (0x20, 0x2020),
        (0x42a0, 0x8400f00a), (0x42a0, 0x8400700a)]);
    assert_eq!(port.waited.get(), 105_000);
}

#[test]
fn absent_cable_bounds_the_wait_and_restores_serial_mode() {
    let port = Port::new(&[(0x42a8, 0x20000)]);
    assert!(!sfp::start(&port));
    assert_eq!(port.waited.get(), 50_000);
    assert_eq!(port.writes.borrow().last(), Some(&(0x42a0, 0x7000)));
}
