//! Opt-in timings for TCP senders and the device submission path.
//! Count locally. Only one operation in 64 reads the clock.
use core::fmt::Write;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use kcore::percpu::{ConstInit, PerCpu};

static ON: AtomicBool = AtomicBool::new(false);

#[repr(align(64))]
struct Counters {
    calls: AtomicU64,
    timed: AtomicU64,
    wait: AtomicU64,
    work: AtomicU64,
    frame: AtomicU64,
    items: AtomicU64,
}

impl ConstInit for Counters {
    const INIT: Self = Self {
        calls: AtomicU64::new(0), timed: AtomicU64::new(0),
        wait: AtomicU64::new(0), work: AtomicU64::new(0), frame: AtomicU64::new(0), items: AtomicU64::new(0),
    };
}

pub(crate) struct Probe(PerCpu<Counters>);
pub(crate) static SEND: Probe = Probe(PerCpu::new());
pub(crate) static ACK: Probe = Probe(PerCpu::new());
pub(crate) static WINDOW: Probe = Probe(PerCpu::new());
pub(crate) static BUFFER: Probe = Probe(PerCpu::new());
pub(crate) static CREDIT: Probe = Probe(PerCpu::new());
pub(crate) static BUILD: Probe = Probe(PerCpu::new());
pub(crate) static QUEUE: Probe = Probe(PerCpu::new());

pub(crate) struct Sample {
    counters: &'static Counters,
    start: u64,
}

impl Probe {
    #[inline]
    pub(crate) fn begin(&'static self) -> Option<Sample> {
        if !ON.load(Relaxed) { return None; }
        let counters = self.0.here();
        if counters.calls.fetch_add(1, Relaxed) % 64 != 0 { return None; }
        Some(Sample { counters, start: kcore::time::boot_time_ns() })
    }

    fn show(&self, label: &str, out: &mut kcore::cmd::Output) {
        let sum = |read: fn(&Counters) -> &AtomicU64| {
            self.0.iter().fold(0u64, |v, c| v.wrapping_add(read(c).load(Relaxed)))
        };
        let _ = writeln!(out, "{label}_calls={} {label}_samples={} {label}_wait_ns={} {label}_work_ns={} {label}_items={}",
            sum(|c| &c.calls), sum(|c| &c.timed), sum(|c| &c.wait), sum(|c| &c.work), sum(|c| &c.items));
    }
}

impl Sample {
    pub(crate) fn finish(self, acquired: u64, items: usize) {
        self.complete(acquired, items, 0);
    }

    pub(crate) fn finish_build(self, items: usize, frame_ns: u64) {
        self.complete(0, items, frame_ns);
    }

    fn complete(self, acquired: u64, items: usize, frame_ns: u64) {
        let end = kcore::time::boot_time_ns();
        let c = self.counters;
        if frame_ns != 0 { c.frame.fetch_add(frame_ns, Relaxed); }
        c.wait.fetch_add(acquired.saturating_sub(self.start), Relaxed);
        c.work.fetch_add(end.saturating_sub(acquired.max(self.start)), Relaxed);
        c.items.fetch_add(items as u64, Relaxed);
        c.timed.fetch_add(1, Relaxed);
    }
}

pub(crate) fn show(setting: Option<bool>, out: &mut kcore::cmd::Output) {
    if let Some(on) = setting { ON.store(on, Relaxed); }
    let _ = writeln!(out, "txdiag={}", usize::from(ON.load(Relaxed)));
    SEND.show("send", out);
    ACK.show("acklock", out);
    WINDOW.show("window", out);
    BUFFER.show("buffer", out);
    CREDIT.show("credit", out);
    BUILD.show("build", out);
    let frame = BUILD.0.iter().fold(0u64, |v, c| v.wrapping_add(c.frame.load(Relaxed)));
    let _ = writeln!(out, "build_frame_ns={frame}");
    QUEUE.show("queue", out);
}
