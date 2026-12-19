//! Control-plane snapshots. No firmware command or printing under a data
//! path lock. The receive lane alone publishes its cumulative counts.
use core::fmt::Write;
use core::sync::atomic::{AtomicU64, AtomicUsize, Ordering::Relaxed};
use kcore::{cmd::Output, numa};
use crate::{layout::counters, Control, PORTS};

#[derive(Default)]
pub struct RxStats {
    pub(crate) cq_node: usize,
    rq_node: usize,
    sq_node: usize,
    initial_local: usize,
    total: usize,
    pub frames: AtomicU64,
    pub passes: AtomicU64,
    pub full: AtomicU64,
    pub no_frame: AtomicU64,
    pub rejected: AtomicU64,
    pub cpu: AtomicUsize,
}

impl RxStats {
    pub fn new(frames: &[net::Frame], cq: u64, rq: u64, sq: u64) -> Self {
        let cq_node = numa::phys_node(cq);
        Self {
            cq_node, rq_node: numa::phys_node(rq), sq_node: numa::phys_node(sq),
            initial_local: frames.iter().filter(|f| numa::phys_node(f.data_phys()) == cq_node).count(),
            total: frames.len(),
            ..Self::default()
        }
    }
}

pub fn show(args: &str, out: &mut Output) {
    let Ok(slot) = args.trim().parse::<usize>() else {
        let _ = writeln!(out, "usage: mlx5stat <function index>");
        return;
    };
    let Some(&Some(port)) = PORTS.get().and_then(|ports| ports.get(slot)) else {
        let _ = writeln!(out, "mlx5stat: no function {slot}");
        return;
    };
    let Some(mut control) = port.control.try_lock() else {
        let _ = writeln!(out, "mlx5stat: busy");
        return;
    };
    if port.stopped.load(core::sync::atomic::Ordering::Acquire) {
        let _ = writeln!(out, "mlx5stat: stopped");
        return;
    }
    let Control { hca, pci, events } = &mut *control;
    let mut p = [0; 0x110];
    let physical = hca.try_exec(pci, &counters::port_request(), &mut p);
    let mut q = [0; 256];
    let rq = events.counter.map(|id| hca.try_exec(pci, &counters::queue_request(id), &mut q));
    let s = events.diag.clone();
    drop(control);

    let dev = &port.dev;
    let _ = writeln!(out, "mlx5 {slot} pci={:02x}:{:02x}.{} rx_cq_node={} rq_node={} sq_node={} initial_rx_on_cq_node={}/{}",
        dev.bus, dev.slot, dev.func, s.cq_node, s.rq_node, s.sq_node, s.initial_local, s.total);
    let _ = writeln!(out, "rx_cqe={} batches={} budget_hits={} no_frame={} rejected={} last_cpu={}",
        s.frames.load(Relaxed), s.passes.load(Relaxed), s.full.load(Relaxed),
        s.no_frame.load(Relaxed), s.rejected.load(Relaxed), s.cpu.load(Relaxed));
    match physical {
        Ok(()) => {
            let v = counters::port(&p);
            let _ = writeln!(out, "rx_unicast={} rx_discards={} rx_errors={} tx_unicast={} tx_discards={} tx_errors={}",
                v.rx_unicast, v.rx_discards, v.rx_errors, v.tx_unicast, v.tx_discards, v.tx_errors);
        }
        Err(e) => { let _ = writeln!(out, "PPCNT unavailable: {e}"); }
    }
    match rq {
        Some(Ok(())) => { let _ = writeln!(out, "out_of_buffer={}", counters::out_of_buffer(&q)); }
        Some(Err(e)) => { let _ = writeln!(out, "RX counter unavailable: {e}"); }
        None => { let _ = writeln!(out, "RX counter unsupported"); }
    }
}
