//! Per-device sender experiments and RX checksum diagnostics.
use super::*;

pub(crate) const USAGE: &str = "usage: net tcp <nic> [fast=on|fast=off|batch=on|batch=off|verify=on|verify=off|timing|timing=on|timing=off|save=copy|save=group|save=share|save=reuse|window=512|window=1024|window=2048]";
const MAX_ACK_GROUP: usize = 32;

pub(crate) struct Control {
    pub(crate) timing: timing::Timing,
    fast: AtomicBool,
    pub(crate) batch: AtomicBool,
    verify: AtomicBool,
    runs: AtomicU64,
    records: AtomicU64,
    groups: AtomicU64,
    grouped: AtomicU64,
    bad_data: AtomicU64,
    bad_ack: AtomicU64,
    bad_control: AtomicU64,
    bad_other: AtomicU64,
    checked: AtomicU64,
    mismatch: AtomicU64,
}

impl Control {
    pub(crate) const fn new() -> Self {
        Self {
            timing: timing::Timing::new(),
            fast: AtomicBool::new(false), batch: AtomicBool::new(false), verify: AtomicBool::new(false),
            runs: AtomicU64::new(0), records: AtomicU64::new(0),
            groups: AtomicU64::new(0), grouped: AtomicU64::new(0),
            bad_data: AtomicU64::new(0), bad_ack: AtomicU64::new(0),
            bad_control: AtomicU64::new(0), bad_other: AtomicU64::new(0),
            checked: AtomicU64::new(0), mismatch: AtomicU64::new(0),
        }
    }

    pub(crate) fn status(&self, mode: Option<&str>, out: &mut kcore::cmd::Output) {
        use core::fmt::Write;
        match mode {
            Some(m @ ("timing" | "timing=on" | "timing=off")) => return self.timing.status(m, out),
            Some(m @ ("fast=on" | "fast=off")) => self.fast.store(m == "fast=on", Ordering::Relaxed),
            Some(m @ ("batch=on" | "batch=off")) => self.batch.store(m == "batch=on", Ordering::Relaxed),
            Some(m @ ("verify=on" | "verify=off")) => self.verify.store(m == "verify=on", Ordering::Relaxed),
            None => {}
            _ => { out.set_status(2); let _ = writeln!(out, "{USAGE}"); return; }
        }
        let count = |v: &AtomicU64| v.load(Ordering::Relaxed);
        let _ = writeln!(out, "ack_fast={} ack_batch={} ack_runs={} ack_records={} ack_groups={} ack_grouped={}",
            self.fast.load(Ordering::Relaxed) as u8, self.batch.load(Ordering::Relaxed) as u8,
            count(&self.runs), count(&self.records), count(&self.groups), count(&self.grouped));
        let data = count(&self.bad_data);
        let ack = count(&self.bad_ack);
        let ctrl = count(&self.bad_control);
        let other = count(&self.bad_other);
        let _ = writeln!(out, "csum_audit={} hw_checked={} hw_mismatch={} tcp_bad_sum={} bad_data={} bad_ack={} bad_control={} bad_other={}",
            self.verify.load(Ordering::Relaxed) as u8, count(&self.checked), count(&self.mismatch),
            data + ack + ctrl + other, data, ack, ctrl, other);
    }

    pub(super) fn audit(&self) -> bool {
        if !self.verify.load(Ordering::Relaxed) { return false; }
        self.checked.fetch_add(1, Ordering::Relaxed);
        true
    }

    // Only the fixed header is known to fit. Never index by an untrusted
    // length or associate a rejected packet with a connection.
    pub(super) fn bad_sum(&self, segment: &[u8], trusted: bool) {
        let hdr = seg::header_len(segment);
        let flags = seg::flags(segment);
        let counter = if hdr < seg::HDR_LEN || hdr > segment.len() {
            &self.bad_other
        } else if flags & (seg::SYN | seg::RST | seg::FIN) != 0 {
            &self.bad_control
        } else if segment.len() > hdr {
            &self.bad_data
        } else if flags == seg::ACK_FLAG {
            &self.bad_ack
        } else {
            &self.bad_other
        };
        counter.fetch_add(1, Ordering::Relaxed);
        if trusted { self.mismatch.fetch_add(1, Ordering::Relaxed); }
    }

    // Only extend the lock hold for adjacent advancing ACKs. Each still
    // goes through handle(), including window, loss and congestion control.
    pub(super) fn extended_group(&self, inner: &Inner, first: &Input<'_>, tail: &[Option<Input<'_>>]) -> Option<usize> {
        if tail.len() < RX_GROUP || !first.payload.is_empty() || !self.batch.load(Ordering::Relaxed)
            || trace::on::<TcpRecv>() || trace::on::<TcpAck>() { return None; }

        let mut last = inner.snd_una;
        let mut count = 0;
        for packet in core::iter::once(Some(*first)).chain(tail.iter().copied()).take(MAX_ACK_GROUP) {
            let Some(p) = packet else { break };
            if !p.follows(first) || !p.payload.is_empty() || seg::flags(p.segment) != seg::ACK_FLAG
                || seg::seq(p.segment) != inner.rcv_nxt { break; }
            let ack = seg::ack(p.segment);
            if !before(last, ack) || before(inner.snd_nxt, ack) { break; }
            last = ack;
            count += 1;
        }
        if count <= RX_GROUP { return None; }
        self.groups.fetch_add(1, Ordering::Relaxed);
        self.grouped.fetch_add(count as u64, Ordering::Relaxed);
        Some(count - 1)
    }
}

/// Retire a clean cumulative prefix with a single ring update. During
/// recovery the ordinary walk also accounts for copies and timeout undo.
pub(super) fn retire(inner: &mut Inner, ack: u32, now_ns: u64, now: u64) -> bool {
    let Some(nic) = &inner.nic else { return false };
    if !nic.ack.fast.load(Ordering::Relaxed) || inner.sent.len < 2
        || inner.state != State::Established || inner.recovery != Recovery::None
        || inner.probe.is_some() || inner.sent.sacked != 0 || inner.sent.lost != 0
        || inner.rack.fack != inner.snd_una { return false; }

    let prior = inner.rack.fack;
    let Some((last, count)) = inner.sent.retire_originals(ack, &inner.rack) else { return false };
    // All ends advance beyond prior FACK, so none can signal reordering.
    // With nondecreasing send times and a single observation time the
    // last RTT is both the latest sample and the minimum of this prefix.
    rack_delivered(&mut inner.rack, last, now_ns, now, prior);
    nic.ack.runs.fetch_add(1, Ordering::Relaxed);
    nic.ack.records.fetch_add(count as u64, Ordering::Relaxed);
    true
}

impl Sent {
    fn retire_originals(&mut self, ack: u32, rack: &Rack) -> Option<(Seg, usize)> {
        let slots = self.slots();
        let cap = slots.len();
        let (left, right) = slots.split_at(self.head);
        let mut time = rack.sent_ns;
        let mut end = rack.end;
        // Validate through an exact boundary before changing the ring.
        // On any exception ack_oldest must still see the entire prefix.
        for (i, &seg) in right.iter().chain(left).take(self.len).enumerate() {
            if seg.fate != Fate::Flying || seg.copies || before(ack, seg.end)
                || !sent_after(seg.sent_ns, seg.end, time, end) { return None; }
            if seg.end == ack {
                if i == 0 { return None; }
                let count = i + 1;
                self.head = (self.head + count) % cap;
                self.len -= count;
                return Some((seg, count));
            }
            time = seg.sent_ns;
            end = seg.end;
        }
        None
    }
}
