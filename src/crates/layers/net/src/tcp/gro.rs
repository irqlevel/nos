//! Coalesce a prefix of one RX harvest. The caller has already checked
//! each packet's checksum and found the live connection under its lock.
//! No pending data or ACK timer survives this call.
use super::*;
use kcore::percpu::{ConstInit, LocalCounter, PerCpu};

pub(crate) const MAX_FRAMES: usize = 64;
const MAX_PAYLOAD: usize = u16::MAX as usize - IP_HDR_LEN - seg::HDR_LEN;
const USAGE: &str = "usage: net gro <nic> [off|pair|8|16|32|64|flows=on|flows=off|view=on|view=off|recycle=on|recycle=off|gather=on|gather=off]";

// A single interface may receive on four different cache domains.
// Each completed run updates just one local line under the connection
// lock. Only the shell needs the sum and maximum over all CPUs.
#[repr(align(64))]
struct RunStats {
    runs: LocalCounter,
    segments: LocalCounter,
    bytes: LocalCounter,
    acks: LocalCounter,
    largest: LocalCounter,
    gathered: LocalCounter,
    write_locks: LocalCounter,
    viewed: LocalCounter,
}

impl ConstInit for RunStats {
    const INIT: Self = Self {
        runs: LocalCounter::new(), segments: LocalCounter::new(),
        bytes: LocalCounter::new(), acks: LocalCounter::new(),
        largest: LocalCounter::new(), gathered: LocalCounter::new(),
        write_locks: LocalCounter::new(), viewed: LocalCounter::new(),
    };
}

pub(crate) struct Gro {
    pub(crate) recycle: crate::frame::recycle::Recycle,
    interval: AtomicUsize,
    flows: AtomicBool,
    view: AtomicBool,
    gather: AtomicBool,
    mixed: AtomicU64,
    stats: PerCpu<RunStats>,
}

impl Gro {
    pub(crate) const fn new() -> Self {
        Self {
            recycle: crate::frame::recycle::Recycle::new(),
            interval: AtomicUsize::new(0), gather: AtomicBool::new(false),
            view: AtomicBool::new(false), flows: AtomicBool::new(false),
            mixed: AtomicU64::new(0), stats: PerCpu::new(),
        }
    }

    // Group two interleaved streams within a single device harvest.
    // Validate before moving anything. A control packet, bad checksum,
    // third tuple, gap or changed window leaves the original order intact.
    // There is no state to retire on another CPU or after this harvest.
    pub(super) fn group_flows(&self, packets: &mut [Option<Input<'_>>]) {
        if packets.len() < 3 || !self.flows.load(Ordering::Relaxed)
            || trace::on::<TcpRecv>() || trace::on::<TcpAck>() { return; }
        let Some(first) = packets[0] else { return };
        if !first.gro_header || !first.plain() || first.payload.is_empty() { return; }

        let mut last: [Option<Input<'_>>; 2] = [None; 2];
        let mut lengths = [0usize; 2];
        // Store a permutation in 64 bytes instead of copying a second
        // array of packet descriptions onto the kernel stack.
        let mut dest = [0u8; MAX_FRAMES];
        let mut mixed = false;
        for (i, &item) in packets.iter().enumerate() {
            let Some(p) = item else { return };
            let lane = usize::from(!p.follows(&first));
            if let Some(prev) = last[lane] {
                let seq = seg::seq(prev.segment).wrapping_add(prev.payload.len() as u32);
                if !p.matches_gro(&prev, seq) { return; }
            } else if !p.gro_header || !p.plain() || p.payload.is_empty() {
                return;
            }
            mixed |= lane == 0 && lengths[1] != 0;
            dest[i] = (lane * MAX_FRAMES + lengths[lane]) as u8;
            lengths[lane] += 1;
            last[lane] = Some(p);
        }
        if !mixed { return; }
        // Each stream has consecutive ranks in arrival order. Convert
        // the second stream's ranks to follow the first and apply cycles.
        for to in &mut dest[..packets.len()] {
            if usize::from(*to) >= MAX_FRAMES {
                *to = (usize::from(*to) - MAX_FRAMES + lengths[0]) as u8;
            }
        }
        for i in 0..packets.len() {
            while usize::from(dest[i]) != i {
                let j = usize::from(dest[i]);
                packets.swap(i, j);
                dest.swap(i, j);
            }
        }
        self.mixed.fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn tune(&self, enable: bool) -> Result<(), &'static str> {
        self.interval.store(if enable { 2 } else { 0 }, Ordering::Relaxed);
        self.gather.store(enable, Ordering::Relaxed);
        self.view.store(false, Ordering::Relaxed);
        self.flows.store(false, Ordering::Relaxed);
        self.recycle.set(enable)
    }

    pub(super) fn views(&self) -> bool { self.view.load(Ordering::Relaxed) }

    pub(crate) fn interval(&self) -> usize {
        self.interval.load(Ordering::Relaxed)
    }

    pub(crate) fn status(&self, mode: Option<&str>, out: &mut kcore::cmd::Output) {
        use core::fmt::Write;
        if let Some(value @ ("flows=on" | "flows=off")) = mode {
            self.flows.store(value == "flows=on", Ordering::Relaxed);
        } else if let Some(value @ ("view=on" | "view=off")) = mode {
            self.view.store(value == "view=on", Ordering::Relaxed);
        } else if let Some(value @ ("gather=on" | "gather=off")) = mode {
            self.gather.store(value == "gather=on", Ordering::Relaxed);
        } else if let Some(value @ ("recycle=on" | "recycle=off")) = mode {
            if let Err(why) = self.recycle.set(value == "recycle=on") {
                let _ = writeln!(out, "net gro: {why}");
                return;
            }
        } else if let Some(mode) = mode {
            let count = match mode {
                "off" => 0,
                "pair" => 2,
                "8" => 8,
                "16" => 16,
                "32" => 32,
                "64" => 64,
                _ => { out.set_status(2); let _ = writeln!(out, "{USAGE}"); return; }
            };
            self.interval.store(count, Ordering::Relaxed);
        }
        let sum = |field: fn(&RunStats) -> &LocalCounter| {
            self.stats.iter().fold(0usize, |total, stats| total.wrapping_add(field(stats).get()))
        };
        let largest = self.stats.iter().map(|s| s.largest.get()).max().unwrap_or(0);
        let _ = writeln!(out, "gro={} gro_runs={} gro_segments={} gro_bytes={} gro_acks={} gro_max={} gro_flows={} gro_mixed={} gro_view={} view_bytes={} view_live_global={}",
            self.interval(), sum(|s| &s.runs), sum(|s| &s.segments),
            sum(|s| &s.bytes), sum(|s| &s.acks),
            largest,
            usize::from(self.flows.load(Ordering::Relaxed)), self.mixed.load(Ordering::Relaxed),
            usize::from(self.views()), sum(|s| &s.viewed), crate::frame::RxView::live());
        let _ = writeln!(out, "gro_gather={} gather_bytes={} gro_write_locks={}",
            usize::from(self.gather.load(Ordering::Relaxed)), sum(|s| &s.gathered),
            sum(|s| &s.write_locks));
        let (enabled, saved, reused, misses) = self.recycle.stats();
        let _ = writeln!(out, "gro_recycle={enabled} rx_saved={saved} rx_reused={reused} rx_fallback={misses}");
    }
}

impl Input<'_> {
    /// A single aggregate can apply one peer window update. In particular
    /// the first and last ACK must not hide a different window in between.
    fn matches_gro(&self, first: &Self, seq: u32) -> bool {
        self.gro_header && !self.payload.is_empty() && self.follows(first)
            && self.peer_mac == first.peer_mac && seg::seq(self.segment) == seq
            && seg::ack(self.segment) == seg::ack(first.segment)
            && seg::window(self.segment) == seg::window(first.segment)
    }
}

impl Tcp {
    /// Consume a whole prefix or leave all input untouched. The only
    /// eligible ACK acknowledges an idle send side. A gap, control flag,
    /// window edge or invalid packet stays on the ordinary path.
    pub(super) fn receive_gro(&'static self, inner: &mut Inner, first: Input<'_>,
                              tail: &[Option<Input<'_>>], gro: &Gro, interval: usize) -> usize {
        if interval == 0 || tail.is_empty() || !first.gro_header || first.payload.is_empty()
            || !first.plain() || inner.state != State::Established || inner.recovery != Recovery::None
            || inner.pending_fin.is_some() || inner.ooo_len != 0 || inner.dsack.is_some()
            || inner.quick_ack != 0 || inner.snd_una != inner.snd_nxt
            || seg::ack(first.segment) != inner.snd_una || seg::seq(first.segment) != inner.rcv_nxt
            || trace::on::<TcpRecv>() || trace::on::<TcpAck>()
        {
            return 0;
        }
        let room = MAX_PAYLOAD.min(inner.recv_buf.free()).min(inner.rcv_wnd as usize).min(owed(inner));
        let mut bytes = first.payload.len();
        let mut count = 1;
        let mut last_seq = inner.rcv_nxt;
        for next in tail {
            let Some(next) = next else { break };
            let seq = inner.rcv_nxt.wrapping_add(bytes as u32);
            if bytes + next.payload.len() > room || !next.matches_gro(&first, seq) {
                break;
            }
            last_seq = seq;
            bytes += next.payload.len();
            count += 1;
        }
        if count == 1 { return 0; }

        // All segments are within the window and carry the same ACK
        // and advertisement. Preserve the newest sequence for SND.WL1.
        self.process_ack(inner, last_seq, seg::ack(first.segment), seg::window(first.segment),
                         now_ms(), false, &[]);
        let mut replies = FrameQueue::new();
        let view = gro.views();
        let mut viewed = 0;
        let parts = core::iter::once(first).chain(tail[..count - 1].iter().map(|p| p.expect("GRO prefix")));
        // The entire run fits the advertised window. Stage its bytes
        // under Inner without advancing the tail. Release every part lock
        // before building ACKs, which must still see successive prefixes.
        // Frame-backed gaps and small or heap rings keep their usual path.
        let staged = if !view && gro.gather.load(Ordering::Relaxed) {
            let ring = &mut inner.recv_buf;
            ring.bulk.as_mut().and_then(|b| {
                b.bytes.put_run(ring.tail % ring.size, bytes, parts.clone().map(|p| p.payload))
            })
        } else {
            None
        };
        let mut locks = staged.unwrap_or(0);
        if staged.is_some() {
            // Validation proved contiguous sequence numbers, even across
            // wrap. The next segment starts at the end of each ACK prefix.
            // Avoid walking every payload again after the gathered write.
            let mut end = interval;
            let mut committed = 0;
            while end < count {
                let next = tail[end - 1].expect("checked GRO prefix");
                let len = seg::seq(next.segment).wrapping_sub(inner.rcv_nxt) as usize;
                self.ack_prefix(inner, len, &mut replies);
                committed += len;
                end += interval;
            }
            self.ack_prefix(inner, bytes - committed, &mut replies);
        } else {
            let mut pending = 0;
            let mut end = interval.min(count);
            let mut credits = if view { inner.recv_buf.view_credits(count) } else { Default::default() };
            for (i, packet) in parts.enumerate() {
                if view && inner.recv_buf.hold(pending, packet, &mut credits) {
                    viewed += packet.payload.len();
                } else {
                    let (written, taken) = inner.recv_buf.put_counted(pending, packet.payload);
                    assert_eq!(written, packet.payload.len());
                    locks += taken;
                }
                pending += packet.payload.len();
                if i + 1 == end {
                    self.ack_prefix(inner, pending, &mut replies);
                    pending = 0;
                    end = (end + interval).min(count);
                }
            }
        }
        // Keep ACK order with respect to a concurrent reader or sender.
        let acks = replies.len();
        Self::submit_segments(inner, &mut replies);
        let stats = gro.stats.here();
        stats.write_locks.add(locks);
        if staged.is_some() { stats.gathered.add(bytes); }
        if viewed != 0 { stats.viewed.add(viewed); }
        stats.runs.add(1);
        stats.segments.add(count);
        stats.bytes.add(bytes);
        stats.acks.add(acks);
        if bytes > stats.largest.get() { stats.largest.set(bytes); }
        count
    }

    fn ack_prefix(&'static self, inner: &mut Inner, len: usize, replies: &mut FrameQueue) {
        inner.recv_buf.commit(len);
        inner.rcv_nxt = inner.rcv_nxt.wrapping_add(len as u32);
        inner.rcv_wnd = inner.recv_buf.free() as u32;
        self.queue_segment(inner, seg::ACK_FLAG, &[], &[], None, replies, false);
    }
}
