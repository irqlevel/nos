//! Opt-in timing of pure ACKs on individual and grouped RX paths. Keep timestamps
//! local to the host. A device clock need not agree with the CPU's.
use core::fmt::Write;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};

const BITS: u32 = 22;
const MASK: u64 = (1 << BITS) - 1;
const UNKNOWN: u64 = (1 << (32 - BITS)) - 1;

// Low 22 bits of host microseconds and a conservative lookback to
// the previous empty check, rounded up in units of 4 us. The lookback
// saturates to unknown. Frames are sampled on dispatch, before retention.
pub(crate) fn pack(seen_ns: u64, empty_ns: u64) -> u32 {
    let seen = seen_ns / 1000;
    let gap = if empty_ns == 0 || empty_ns > seen_ns {
        UNKNOWN
    } else {
        (seen - empty_ns / 1000).div_ceil(4).min(UNKNOWN)
    };
    ((gap << BITS) | (seen & MASK)) as u32
}

fn unpack(stamp: u32, now: u64) -> Option<(u64, Option<u64>)> {
    let age = now.wrapping_sub(u64::from(stamp)) & MASK;
    // Reject a clock reversal or an implausibly old observation.
    if age > MASK / 2 { return None; }
    let seen = now.checked_sub(age)?;
    let gap = u64::from(stamp >> BITS);
    let empty = if gap == UNKNOWN { None } else { seen.checked_sub(gap * 4) };
    Some((seen, empty))
}

// Bin 0 is zero whole us. Bin i spans [2^(i-1), 2^i) us, with a
// final open bucket from 2048 us. Read deltas between idle snapshots.
const BINS: usize = 13;
struct Hist([AtomicU64; BINS]);

impl Hist {
    const fn new() -> Self { Self([const { AtomicU64::new(0) }; BINS]) }

    fn add(&self, us: u64) {
        let i = (u64::BITS - us.leading_zeros()) as usize;
        self.0[i.min(BINS - 1)].fetch_add(1, Relaxed);
    }
}

#[repr(align(64))]
struct Counts {
    enter: Hist,
    done: Hist,
    upper: Hist,
    probe_done: Hist,
    probe_lag: Hist,
    seen_before: AtomicU64,
    empty_after: AtomicU64,
    uncertain: AtomicU64,
    invalid: AtomicU64,
}

impl Counts {
    const fn new() -> Self {
        Self {
            enter: Hist::new(), done: Hist::new(), upper: Hist::new(),
            probe_done: Hist::new(), probe_lag: Hist::new(),
            seen_before: AtomicU64::new(0), empty_after: AtomicU64::new(0),
            uncertain: AtomicU64::new(0), invalid: AtomicU64::new(0),
        }
    }
}

pub(crate) struct Timing {
    on: AtomicBool,
    // These rare events count even with timing off. A host-wide delta
    // also includes management traffic on unrelated interfaces.
    pub(super) probes: AtomicU64,
    pub(super) dsacks: AtomicU64,
    pub(super) timeouts: AtomicU64,
    // Keep consecutive connection slots on different cache lines.
    counts: [Counts; 4],
}

impl Timing {
    pub(super) const fn new() -> Self {
        Self {
            on: AtomicBool::new(false), counts: [const { Counts::new() }; 4],
            probes: AtomicU64::new(0), dsacks: AtomicU64::new(0), timeouts: AtomicU64::new(0),
        }
    }

    pub(crate) fn enabled(&self) -> bool { self.on.load(Relaxed) }

    pub(super) fn status(&self, mode: &str, out: &mut kcore::cmd::Output) {
        if mode != "timing" { self.on.store(mode == "timing=on", Relaxed); }
        let sum = |get: fn(&Counts) -> &AtomicU64| {
            self.counts.iter().map(|c| get(c).load(Relaxed)).sum::<u64>()
        };
        let _ = writeln!(out, "ack_timing={} invalid={} seen_before={} empty_after={} uncertain={}",
            u8::from(self.enabled()), sum(|c| &c.invalid), sum(|c| &c.seen_before),
            sum(|c| &c.empty_after), sum(|c| &c.uncertain));
        let _ = writeln!(out, "probes={} dsacks={} timeouts={}",
            self.probes.load(Relaxed), self.dsacks.load(Relaxed), self.timeouts.load(Relaxed));
        let mut show = |name: &str, get: fn(&Counts) -> &Hist| {
            let _ = write!(out, "{name}");
            for i in 0..BINS {
                let v = self.counts.iter().map(|c| get(c).0[i].load(Relaxed)).sum::<u64>();
                let _ = write!(out, " {v}");
            }
            let _ = writeln!(out);
        };
        show("enter_us", |c| &c.enter);
        show("done_us", |c| &c.done);
        show("upper_us", |c| &c.upper);
        show("probe_done_us", |c| &c.probe_done);
        show("probe_lag_us", |c| &c.probe_lag);
    }
}

pub(super) struct Sample {
    stamp: u32,
    enter: u64,
    una: u32,
    probe_ns: u64,
}

impl Sample {
    pub(super) fn start(stamp: u32, inner: &super::Inner) -> Self {
        Self {
            stamp, enter: kcore::time::boot_time_ns() / 1000, una: inner.snd_una,
            probe_ns: inner.probe.map_or(0, |p| p.at_ns),
        }
    }

    pub(super) fn finish(self, timing: &Timing, inner: &mut super::Inner) {
        let now = kcore::time::boot_time_ns() / 1000;
        let c = &timing.counts[usize::from(inner.slot) % timing.counts.len()];
        // handle() may clear the probe or keep it pending until a DSACK.
        // Count only the first advance, even within a group of pure ACKs.
        let advanced = self.probe_ns != 0 && self.una != inner.snd_una;
        if advanced {
            if let Some(p) = &mut inner.probe { p.at_ns = 0; }
        }
        let Some((seen, empty)) = unpack(self.stamp, self.enter).filter(|_| now >= self.enter) else {
            c.invalid.fetch_add(1, Relaxed);
            return;
        };
        c.enter.add(self.enter - seen);
        c.done.add(now - seen);
        if let Some(t) = empty { c.upper.add(now + 1 - t); }
        if advanced {
            let probe = self.probe_ns / 1000;
            c.probe_done.add(now - seen);
            let counter = if seen < probe {
                &c.seen_before
            } else {
                c.probe_lag.add(seen - probe);
                if empty.is_some_and(|t| t > probe) { &c.empty_after } else { &c.uncertain }
            };
            counter.fetch_add(1, Relaxed);
        }
    }
}
