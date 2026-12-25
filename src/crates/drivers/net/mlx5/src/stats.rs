//! Control-plane snapshots. No firmware command or printing under a data
//! path lock. The receive lane alone publishes its cumulative counts.
use core::fmt::Write;
use core::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering::Relaxed};
use kcore::{cmd::Output, numa};
use crate::{eth::RssMode, layout::counters, Control, PORTS};

#[derive(Default)]
pub struct RxStats {
    pub(crate) cq_node: usize,
    rq_node: usize,
    sq_node: usize,
    initial_local: usize,
    total: usize,
    pub depth: AtomicUsize,
    pub burst: AtomicBool,
    pub lanes: [Lane; crate::layout::rss::LANES],
    pub no_frame: AtomicU64,
    pub rejected: AtomicU64,
}

#[derive(Default)]
#[repr(align(64))]
pub struct Lane {
    pub initial_local: AtomicUsize,
    pub posted: AtomicUsize,
    pub extra: AtomicU64,
    pub frames: AtomicU64,
    pub passes: AtomicU64,
    pub full: AtomicU64,
    pub cpu: AtomicUsize,
}

#[derive(Default)]
#[repr(align(64))]
pub struct Send {
    pub frames: AtomicU64,
    pub bells: AtomicU64,
    pub completions: AtomicU64,
    pub requests: AtomicU64,
    pub lso: AtomicU64,
    pub bulk: AtomicU64,
    pub segments: AtomicU64,
    pub stalls: AtomicU64,
}

impl RxStats {
    pub fn new(frames: &[net::Frame], cq: u64, rq: u64, sq: u64) -> Self {
        let cq_node = numa::phys_node(cq);
        Self {
            cq_node, rq_node: numa::phys_node(rq), sq_node: numa::phys_node(sq),
            initial_local: frames.iter().filter(|f| numa::phys_node(f.data_phys()) == cq_node).count(),
            total: frames.len(),
            depth: AtomicUsize::new(crate::layout::refill::NORMAL),
            ..Self::default()
        }
    }
}

// Both callers hold the non-blocking control lock. RSS is optional:
// the direct rule is already installed. Leave the other improvements
// available even when the firmware refuses the additional rule.
fn profile(port: &crate::Port, nic: net::Nic, c: &mut Control, enable: bool) -> Result<(), &'static str> {
    let Control { hca, pci, events } = c;
    let mut result = Ok(());
    if let Some(rss) = &mut events.rss {
        if enable && rss.active.is_some_and(|mode| mode != RssMode::Tuple) {
            return Err("set rss=off before changing the hash");
        }
        if rss.switch(hca, pci, enable.then_some(RssMode::Tuple)).is_err() {
            if !enable { return Err("cannot disable RSS"); }
            result = Err("RSS unavailable, using direct receive");
        }
    }
    let spread = enable && port.tx_lanes > 1;
    let checksum = enable && hca.caps.checksum;
    let (tso, bulk) = crate::policy::segmentation(checksum, hca.caps.lso_bytes, hca.caps.lso_segments);
    events.diag.depth.store(if enable { events.diag.total } else { crate::layout::refill::NORMAL }, Relaxed);
    events.diag.burst.store(false, Relaxed);
    port.spread.store(spread, Relaxed);
    port.rx_checksum.store(checksum, Relaxed);
    port.tx_checksum.store(checksum, Relaxed);
    port.tso.store(tso, Relaxed);
    port.bulk.store(bulk, Relaxed);
    let recycle = nic.tune_tcp_queues(enable, spread);
    result.and(recycle)
}

pub(crate) fn autostart(port: &crate::Port, nic: net::Nic) {
    // The port is not yet visible to polling tasks.
    let mut c = port.control.try_lock().expect("unpublished port");
    if let Err(why) = profile(port, nic, &mut c, true) {
        alarm!("mlx5: partial auto setup: {why}");
    }
    say!("mlx5: {} auto RX {}/{} TX {} checksum {} bulk {} DMA node {}",
        core::str::from_utf8(nic.name()).unwrap_or("?"), port.lanes, c.events.diag.total, port.tx_lanes,
        port.tx_checksum.load(Relaxed), port.bulk.load(Relaxed), port.rx_node);
}

pub fn show(args: &str, out: &mut Output) {
    let mut args = args.split_whitespace();
    let usage = "usage: mlx5stat <function index> [irq=on|off|profile=auto|off|depth=1024|2048|4096|burst=on|off|rss=on|off|ports|source|service|txq=on|off|csum=off|tx|rx|both|tso=off|on|2|bulk]";
    let Some(slot) = args.next().and_then(|s| s.parse::<usize>().ok()) else {
        out.set_status(2);
        let _ = writeln!(out, "{usage}");
        return;
    };
    let mut irq = None;
    let mut tune = None;
    let mut depth = None;
    let mut burst = None;
    let mut tso = None;
    let mut steering = None;
    let mut spread = None;
    let mode = match (args.next(), args.next()) {
        (Some(arg @ ("rss=on" | "rss=off" | "rss=ports" | "rss=source" | "rss=service")), None) => {
            steering = Some(match arg {
                "rss=ports" => Some(RssMode::Ports),
                "rss=source" => Some(RssMode::Source),
                "rss=service" => Some(RssMode::Service),
                "rss=on" => Some(RssMode::Tuple),
                _ => None,
            });
            None
        }
        (None, None) => None,
        (Some(arg @ ("irq=on" | "irq=off")), None) => {
            irq = Some(arg == "irq=on");
            None
        }
        (Some(arg @ ("profile=auto" | "profile=off")), None) => {
            tune = Some(arg == "profile=auto");
            None
        }
        (Some(arg @ ("burst=on" | "burst=off")), None) => {
            burst = Some(arg == "burst=on");
            None
        }
        (Some(arg), None) if arg.starts_with("depth=") => {
            depth = arg.strip_prefix("depth=");
            None
        }
        (Some(arg @ ("txq=on" | "txq=off")), None) => {
            spread = Some(arg == "txq=on");
            None
        }
        (Some(arg @ ("tso=on" | "tso=off" | "tso=2" | "tso=bulk")), None) => {
            tso = Some(arg);
            None
        }
        (Some("csum=off"), None) => Some((false, false)),
        (Some("csum=tx"), None) => Some((true, false)),
        (Some("csum=rx"), None) => Some((false, true)),
        (Some("csum=both"), None) => Some((true, true)),
        _ => {
            out.set_status(2);
            let _ = writeln!(out, "{usage}");
            return;
        }
    };
    let Some(&Some((port, nic))) = PORTS.get().and_then(|ports| ports.get(slot)) else {
        out.set_status(1);
        let _ = writeln!(out, "mlx5stat: no function {slot}");
        return;
    };
    if let Some(enable) = irq {
        if enable && port.notify.vector().is_none() {
            out.set_status(1);
            let _ = writeln!(out, "mlx5stat: no MSI-X vector, keeping periodic polling");
            return;
        }
        port.notify.enabled.store(enable, core::sync::atomic::Ordering::Release);
    }
    let Some(mut control) = port.control.try_lock() else {
        out.set_status(1);
        let _ = writeln!(out, "mlx5stat: busy");
        return;
    };
    if port.stopped.load(core::sync::atomic::Ordering::Acquire) {
        out.set_status(1);
        let _ = writeln!(out, "mlx5stat: stopped");
        return;
    }
    let warning = tune.and_then(|enable| profile(port, nic, &mut control, enable).err());
    let Control { hca, pci, events } = &mut *control;
    if let Some(value) = depth {
        let Some(n) = crate::layout::refill::target(value, events.diag.total) else {
            let capacity = events.diag.total;
            drop(control);
            out.set_status(2);
            let _ = writeln!(out, "mlx5stat: depth must be 1024, 2048 or 4096 up to {capacity}, boot with mlx5rx={slot} for more");
            return;
        };
        events.diag.depth.store(n, Relaxed);
    }
    if let Some(on) = burst {
        events.diag.burst.store(on, Relaxed);
    }
    if let Some(on) = spread {
        if on && port.tx_lanes == 1 {
            drop(control);
            out.set_status(1);
            let _ = writeln!(out, "mlx5stat: no extra SQs, boot with mlx5tx={slot}");
            return;
        }
        port.spread.store(on, Relaxed);
    }
    if let Some(mode) = steering {
        let Some(rss) = &mut events.rss else {
            drop(control);
            out.set_status(1);
            let _ = writeln!(out, "mlx5stat: no RSS queues, boot with mlx5rss={slot}");
            return;
        };
        if mode.is_some() && rss.active.is_some() && mode != rss.active {
            drop(control);
            out.set_status(1);
            let _ = writeln!(out, "mlx5stat: set rss=off before changing the hash");
            return;
        }
        if let Err(e) = rss.switch(hca, pci, mode) {
            drop(control);
            out.set_status(1);
            let _ = writeln!(out, "mlx5stat: cannot switch RSS: {e}");
            return;
        }
    }
    let rss = events.rss.as_ref().and_then(|r| r.active);
    let capable = hca.caps.checksum;
    let bytes = hca.caps.lso_bytes;
    let segments = hca.caps.lso_segments;
    if let Some(value) = tso {
        let n = match value {
            "tso=off" => 0,
            _ if !port.tx_checksum.load(Relaxed) || bytes < 512 || segments < 2 => {
                drop(control);
                out.set_status(1);
                let _ = writeln!(out, "mlx5stat: TSO requires TX checksums and hardware LSO support");
                return;
            }
            "tso=2" => 2,
            _ => segments,
        };
        // Publish a conservative limit even for a peer using the full MSS.
        // Queued requests retain their own size across mode changes.
        let bulk = if value == "tso=bulk" { crate::policy::segmentation(true, bytes, n).1 } else { 0 };
        if value == "tso=bulk" && bulk < 2 {
            drop(control);
            out.set_status(1);
            let _ = writeln!(out, "mlx5stat: insufficient LSO payload capacity");
            return;
        }
        port.bulk.store(bulk, Relaxed);
        port.tso.store(n, Relaxed);
    }
    if let Some((tx, rx)) = mode {
        if (tx || rx) && !capable {
            drop(control);
            out.set_status(1);
            let _ = writeln!(out, "mlx5stat: checksum offload unavailable");
            return;
        }
        if !tx { port.bulk.store(0, Relaxed); port.tso.store(0, Relaxed); }
        port.tx_checksum.store(tx, Relaxed);
        port.rx_checksum.store(rx, Relaxed);
    }
    let mut p = [0; 0x110];
    let physical = hca.try_exec(pci, &counters::port_request(), &mut p);
    let mut q = [0; 256];
    let rq = events.counter.map(|id| hca.try_exec(pci, &counters::queue_request(id), &mut q));
    let s = events.diag.clone();
    drop(control);

    if let Some(why) = warning {
        out.set_status(1);
        let _ = writeln!(out, "mlx5stat: {why}");
    }
    let dev = &port.dev;
    let _ = writeln!(out, "mlx5 {slot} pci={:02x}:{:02x}.{} rx_cq_node={} rq_node={} sq_node={} initial_rx_on_cq_node={}/{}",
        dev.bus, dev.slot, dev.func, s.cq_node, s.rq_node, s.sq_node, s.initial_local, s.total);
    let _ = writeln!(out, "interface={} pci_node={} poll_node={}",
        core::str::from_utf8(nic.name()).unwrap_or("?"),
        crate::node(slot).map_or(-1, |n| n as i32), nic.poll_node().map_or(-1, |n| n as i32));
    let n = &port.notify;
    let _ = writeln!(out, "irq={} vector={} interrupts={} cq_arms={} cq_events={} parked={:#x} idle_waits={}",
        usize::from(n.enabled.load(Relaxed)), n.vector().unwrap_or(0), n.interrupts.load(Relaxed),
        n.arms.load(Relaxed), n.completions.load(Relaxed),
        (0..port.lanes.max(port.tx_lanes)).fold(0usize, |m, i| m | (usize::from(n.lane(i).parked.load(Relaxed)) << i)),
        (0..port.lanes.max(port.tx_lanes)).map(|i| n.lane(i).sleeps.load(Relaxed)).sum::<u64>());
    let _ = writeln!(out, "rx_cqe={} batches={} budget_hits={} no_frame={} rejected={} last_cpu={}",
        s.lanes.iter().map(|l| l.frames.load(Relaxed)).sum::<u64>(),
        s.lanes.iter().map(|l| l.passes.load(Relaxed)).sum::<u64>(),
        s.lanes.iter().map(|l| l.full.load(Relaxed)).sum::<u64>(),
        s.no_frame.load(Relaxed), s.rejected.load(Relaxed), s.lanes[0].cpu.load(Relaxed));
    let _ = writeln!(out, "rss={} queues={} ports={} source={} service={}", usize::from(rss.is_some()), port.lanes,
        usize::from(rss == Some(RssMode::Ports)), usize::from(rss == Some(RssMode::Source)),
        usize::from(rss == Some(RssMode::Service)));
    let _ = writeln!(out, "capacity={} depth={} burst={}", s.total, s.depth.load(Relaxed), usize::from(s.burst.load(Relaxed)));
    for (i, lane) in s.lanes[..port.lanes].iter().enumerate() {
        let _ = writeln!(out, "rq{i}_frames={} rq{i}_cpu={} rq{i}_full={} rq{i}_local={}",
            lane.frames.load(Relaxed), lane.cpu.load(Relaxed), lane.full.load(Relaxed), lane.initial_local.load(Relaxed));
        let _ = writeln!(out, "rq{i}_posted={} rq{i}_extra={}", lane.posted.load(Relaxed), lane.extra.load(Relaxed));
    }
    let _ = writeln!(out, "csum_cap={} tx_csum={} rx_csum={} tx_offloaded={} rx_verified={}",
        usize::from(capable), usize::from(port.tx_checksum.load(Relaxed)), usize::from(port.rx_checksum.load(Relaxed)),
        port.tx_offloaded.load(Relaxed), port.rx_verified.load(Relaxed));
    let _ = writeln!(out, "tso={} tso_max={} tso_bytes={} bulk={}", port.tso.load(Relaxed), segments, bytes, port.bulk.load(Relaxed));
    let _ = writeln!(out, "txq={} sqs={}", usize::from(port.spread.load(Relaxed)), port.tx_lanes);
    for (i, lane) in port.sent[..port.tx_lanes].iter().enumerate() {
        let _ = writeln!(out, "sq{i}_frames={} sq{i}_bells={} sq{i}_done={}",
            lane.frames.load(Relaxed), lane.bells.load(Relaxed), lane.completions.load(Relaxed));
        let _ = writeln!(out, "sq{i}_wqes={} sq{i}_tso={} sq{i}_segments={} sq{i}_stalls={} sq{i}_bulk={}",
            lane.requests.load(Relaxed), lane.lso.load(Relaxed), lane.segments.load(Relaxed), lane.stalls.load(Relaxed), lane.bulk.load(Relaxed));
    }
    match physical {
        Ok(()) => {
            let v = counters::port(&p);
            let _ = writeln!(out, "rx_unicast={} rx_discards={} rx_errors={} tx_unicast={} tx_discards={} tx_errors={}",
                v.rx_unicast, v.rx_discards, v.rx_errors, v.tx_unicast, v.tx_discards, v.tx_errors);
        }
        Err(e) => { out.set_status(1); let _ = writeln!(out, "PPCNT unavailable: {e}"); }
    }
    match rq {
        Some(Ok(())) => { let _ = writeln!(out, "out_of_buffer={}", counters::out_of_buffer(&q)); }
        Some(Err(e)) => { out.set_status(1); let _ = writeln!(out, "RX counter unavailable: {e}"); }
        None => { let _ = writeln!(out, "RX counter unsupported"); }
    }
}
