//! The machine the network layer runs on: the fuzzers' common one
//! (`common::machine`: the kernel's C++ half, the CPUs that run its tasks
//! one at a time, its allocator), and what the network adds to it -- its
//! NIC (`nic`), the command line's network parameters, and netconsole,
//! which the C++ tracer hands every line to.

pub mod nic;

pub use crate::common::machine::*;

use std::sync::Mutex;

/// eth0's MAC, QEMU's default.
pub const ETH0_MAC: [u8; 6] = [0x52, 0x54, 0x00, 0x12, 0x34, 0x56];
/// How many frames the pool is built with: fewer than the kernel's 4096,
/// so that an input can run it dry.
pub const POOL_FRAMES: usize = 512;

/// Boots the machine, once, in the parent every input's process is forked
/// from: the pool built, eth0 registered, TCP set up, the network layer's
/// commands in the table -- as the kernel's boot does them, in its order.
/// No thread is made and none parked: see `sched::boot`. TCP's timer is a
/// task, so each input starts its own (`begin`).
pub fn boot() {
    sched::boot();
    set_trace_sink(netconsole_log);
    let split = std::env::var_os("NOS_TEST_SPLIT_POOL").is_some();
    let remote = if split { 64 } else { 0 };
    if split {
        assert_eq!(net::frame::rust_netframe_pool_add(1, remote), 0);
    }
    if !net::frame::POOL.setup(POOL_FRAMES - remote) {
        panic!("the frame pool would not build");
    }
    if split {
        // Model boot on node zero posting node one's RQ. Returning the
        // frames here must put them back into the same remote ring.
        let cycle = || {
            let v: Vec<_> = (0..remote).map(|_| net::Frame::alloc_rx_on(2048, 1).unwrap()).collect();
            let mut ids = v.iter().map(|f| f.data_phys()).collect::<Vec<_>>();
            ids.sort_unstable();
            ids
        };
        let first = cycle();
        assert_eq!(first, cycle());
        assert_eq!(net::frame::POOL.in_flight(), 0);
        assert_eq!(net::frame::POOL.stats().in_ring, POOL_FRAMES);
    }
    if net::register("eth0", ETH0_MAC, &nic::DRIVERS[0], (), ()).is_none() {
        panic!("eth0 would not register");
    }
    if !net::tcp::TCP.init() {
        panic!("TCP would not start");
    }
    net::init();
}

/// Each input's start, in its own process: TCP's timer's task, which the
/// kernel's boot starts after setting TCP up -- and which each input's
/// audit stops (`targets::audit_but`).
pub fn begin() {
    if !sched::kernel(|| net::tcp::TCP.start_timer()) {
        panic!("TCP's timer would not start");
    }
}

/// Every line the tracer makes, to netconsole: from whatever context traced
/// it, with whatever lock is held.
fn netconsole_log(line: &[u8]) {
    // SAFETY: the line is `line.len()` readable bytes.
    sched::kernel(|| unsafe { net::abi::rust_netconsole_log(line.as_ptr(), line.len()) });
}

/* ---- the kernel command line ---- */

#[derive(Clone, Copy, Default)]
pub struct Params {
    pub rxpoll_on: bool,
    pub netconsole: Option<(u32, u16, usize)>,
    /// The words of the command line after its first, which the network
    /// layer reads eth0's settings off where nothing has decided them --
    /// as here, where no root is read (`net::settings::current`): `dhcp=off`
    pub words: &'static str,
}

static PARAMS: Mutex<Params> = Mutex::new(Params { rxpoll_on: false, netconsole: None, words: "" });

pub fn params() -> Params {
    *PARAMS.lock().unwrap_or_else(|e| e.into_inner())
}

pub fn set_params(p: Params) {
    *PARAMS.lock().unwrap_or_else(|e| e.into_inner()) = p;
}

#[no_mangle]
pub extern "C" fn kernel_param_rxpoll_on() -> i32 {
    params().rxpoll_on as i32
}

/// # Safety
/// The three are writable.
#[no_mangle]
pub unsafe extern "C" fn kernel_netconsole_params(ip: *mut u32, port: *mut u16, tail_kb: *mut usize) -> i32 {
    match params().netconsole {
        Some((i, p, t)) => {
            // SAFETY: `kcore::net::netconsole_params`'s locals.
            unsafe {
                *ip = i;
                *port = p;
                *tail_kb = t;
            }
            1
        }
        None => 0,
    }
}

/* ---- what the system provider reads of the boot: the host API's target ---- */

/// The command line, as `sn_printf` would put it: cut to fit,
/// NUL-terminated; the bytes written, the NUL aside.
///
/// # Safety
/// `buf` is `len` writable bytes.
#[no_mangle]
pub unsafe extern "C" fn kernel_cmdline_string(buf: *mut u8, len: usize) -> usize {
    let words = params().words;
    let line = if words.is_empty() { String::from("net-fuzz") } else { format!("net-fuzz {}", words) };
    if buf.is_null() || len == 0 {
        return 0;
    }
    let n = line.len().min(len - 1);
    // SAFETY: the caller's buffer, `n + 1 <= len` bytes of it.
    unsafe {
        core::ptr::copy_nonoverlapping(line.as_ptr(), buf, n);
        *buf.add(n) = 0;
    }
    n
}

/// The machine's NIC is code: no interrupt source counts anything.
#[no_mangle]
pub extern "C" fn kernel_interrupt_source_count() -> usize {
    0
}

#[no_mangle]
pub extern "C" fn kernel_interrupt_source(_index: usize, _name: *mut u8, _name_len: usize) -> isize {
    -1
}
