//! The kernel log over UDP: `netconsole=ip:port`.
//!
//! Every line the tracer produces is captured the moment it is produced --
//! from any context, a hard IRQ's included -- into a ring, and a drain task
//! ships it to the collector. While the network is down the lines simply
//! accumulate; the ring keeps the newest and counts what it had to drop.
//!
//! On a machine with no serial port this is the only console there is, and
//! the three things it is careful about are all scars:
//!
//! - Every datagram carries a sequence number, because a log that stops
//!   because the uplink dropped the rest of a burst looks exactly like a log
//!   that stops because the machine wedged, and the difference is the whole
//!   answer when debugging a hang.
//! - The drain is paced. A backlog sent as fast as the NIC takes it is tens
//!   of datagrams in a couple of milliseconds, and everything past the first
//!   few dies in the narrowest queue on the way -- which is the far end of
//!   the log, the part worth reading.
//! - Records are consumed only once a datagram has actually gone. Consuming
//!   them first turned any transmit hiccup into a silent blackout.
//!
//! The panic path writes and drains without taking the lock: another CPU may
//! hold it and is on its way to a halt, so waiting for it would spend the
//! panic rather than report it.

use core::sync::atomic::{AtomicBool, AtomicU16, AtomicU32, AtomicUsize, Ordering};

use crate::nic::Nic;
use kcore::sync::IrqSpinLock;
use kcore::task::TaskHandle;
use kcore::klog;

use crate::abi;
use crate::arp;
use crate::udp;
use crate::wire::Mac;

/// A record is a two-byte length and that many bytes of text; either may
/// straddle the wrap, so both go through the byte-wise push and pop.
const RECORD_HDR: usize = 2;
const MAX_RECORD: usize = 512;

/// The four bytes 'N','O','S','C' and a little-endian u32 sequence number,
/// counting datagrams from the first sent. A collector that does not know
/// the header treats the whole datagram as text, so an old one still works
/// -- it just cannot report gaps.
const DGRAM_HDR: usize = 8;
const MAGIC: [u8; 4] = *b"NOSC";

/// Enough for a full boot log, so a collector started late still gets it.
/// Everything traced before the device has an address lives here, and on a
/// twenty-CPU server that is most of a boot -- measured at 74 KiB in QEMU,
/// and a real machine prints more.
const RING_SIZE: usize = 1024 * 1024;

/// One datagram, header included; well under the MTU.
const DGRAM_MAX: usize = 1400;

const IDLE_POLL_MS: u64 = 2;
const NO_LINK_POLL_MS: u64 = 200;
/// After a datagram the device refused. The records stay in the ring, so
/// this is how fast a wedged transmit path is retried -- without it the
/// drain loop spins a CPU and shreds the backlog.
const TX_RETRY_MS: u64 = 20;
/// Between two datagrams that both had something to send.
const SEND_PACE_MS: u64 = 1;
/// The most datagrams the drain sends once it is told to stop: a full ring
/// is some 750 of them.
const STOP_FLUSH_MAX: u32 = 1024;

/// What the panic path will try to push out, so a wedged ring cannot turn a
/// panic into an endless loop.
const PANIC_MAX_PACKETS: u32 = 64;
/// Refusals after which it gives up on the device. A ring that is merely
/// full drains while the same datagram is retried; one that is wedged never
/// will.
const PANIC_MAX_TX_RETRIES: u32 = 8;
/// How much undrained backlog the panic path keeps in front of the report.
const PANIC_BACKLOG_KEEP: usize = 8 * 1024;

struct Ring {
    buf: [u8; RING_SIZE],
    /// The oldest byte
    head: usize,
    /// Bytes in the ring
    used: usize,
    /// Records evicted because the ring was full
    dropped: usize,
    /// Bytes evicted from the head, ever, wrapping -- to make room, or
    /// trimmed: what a sender that peeked a batch takes off what it pops
    /// once the batch is out, since they were the batch's oldest.
    evicted: usize,
}

impl Ring {
    fn push(&mut self, src: &[u8]) {
        let tail = (self.head + self.used) % RING_SIZE;
        let first = (RING_SIZE - tail).min(src.len());

        self.buf[tail..tail + first].copy_from_slice(&src[..first]);
        if src.len() > first {
            self.buf[..src.len() - first].copy_from_slice(&src[first..]);
        }
        self.used += src.len();
    }

    /// Takes `len` bytes off the head, into `dst` when there is one.
    fn pop(&mut self, mut len: usize, mut dst: Option<&mut [u8]>) {
        if len > self.used {
            len = self.used;
        }
        let first = (RING_SIZE - self.head).min(len);

        if let Some(dst) = dst.as_mut() {
            dst[..first].copy_from_slice(&self.buf[self.head..self.head + first]);
            if len > first {
                dst[first..len].copy_from_slice(&self.buf[..len - first]);
            }
        }

        self.head = (self.head + len) % RING_SIZE;
        self.used -= len;
    }

    /// The length of the record at the head, when there is a whole one.
    fn head_record_len(&self) -> Option<usize> {
        if self.used < RECORD_HDR {
            return None;
        }
        let lo = self.buf[self.head] as usize;
        let hi = self.buf[(self.head + 1) % RING_SIZE] as usize;
        let len = lo | (hi << 8);

        if len + RECORD_HDR > self.used { None } else { Some(len) }
    }

    fn drop_oldest(&mut self) {
        match self.head_record_len() {
            Some(len) => {
                self.pop(RECORD_HDR + len, None);
                self.dropped += 1;
                self.evicted = self.evicted.wrapping_add(RECORD_HDR + len);
            }
            None => {
                /* Should not happen; start again rather than spin */
                self.head = 0;
                self.used = 0;
            }
        }
    }

    /// Drop whole records off the head until the leading `region` bytes are
    /// down to `keep`.
    fn trim_head(&mut self, mut region: usize, keep: usize) {
        while region > keep {
            let len = match self.head_record_len() {
                Some(len) => len,
                None => break,
            };
            let record = RECORD_HDR + len;
            if record > region {
                break;
            }
            self.pop(record, None);
            self.dropped += 1;
            self.evicted = self.evicted.wrapping_add(record);
            region -= record;
        }
    }

    fn append(&mut self, text: &[u8]) {
        let need = RECORD_HDR + text.len();
        if need > RING_SIZE {
            return;
        }

        /* Full: the newest lines are the interesting ones, so the oldest
         * records go rather than what is being logged now. */
        while self.used + need > RING_SIZE {
            self.drop_oldest();
        }

        self.push(&[(text.len() & 0xFF) as u8, ((text.len() >> 8) & 0xFF) as u8]);
        self.push(text);
    }

    /// A batch peeked when `evicted` was what it was, and sent: off the head.
    /// Whatever was evicted since came off the head first, where the batch
    /// began, so it is that much less -- all of it gone, perhaps. Popping it
    /// whole ate live records; not popping it at all sent the rest of it
    /// again.
    fn pop_sent(&mut self, consumed: usize, evicted: usize) {
        let gone = self.evicted.wrapping_sub(evicted);
        if gone < consumed {
            self.pop(consumed - gone, None);
        }
    }

    /// As many whole records as fit in `out`, without consuming them. What
    /// they occupy in the ring comes back with the length filled, and the
    /// caller pops that once the datagram is actually out.
    fn peek_batch(&self, out: &mut [u8]) -> (usize, usize) {
        let mut filled = 0;
        let mut consumed = 0;
        let mut at = self.head;
        let mut left = self.used;

        loop {
            if left < RECORD_HDR {
                break;
            }
            let lo = self.buf[at] as usize;
            let hi = self.buf[(at + 1) % RING_SIZE] as usize;
            let len = lo | (hi << 8);

            if len + RECORD_HDR > left || filled + len > out.len() {
                break;
            }

            at = (at + RECORD_HDR) % RING_SIZE;
            left -= RECORD_HDR;

            let first = (RING_SIZE - at).min(len);
            out[filled..filled + first].copy_from_slice(&self.buf[at..at + first]);
            if len > first {
                out[filled + first..filled + len].copy_from_slice(&self.buf[..len - first]);
            }

            at = (at + len) % RING_SIZE;
            left -= len;
            filled += len;
            consumed += RECORD_HDR + len;
        }

        (filled, consumed)
    }
}

/// What the log's lock guards: the ring, the number the next datagram gets,
/// and the device they go out on.
struct Log {
    ring: Ring,
    seq: u32,
    /// Bytes of backlog in front of a panic's report
    panic_backlog: usize,
    nic: Option<Nic>,
}

/// What a turn of the drain did.
enum Next {
    /// The ring had nothing to send.
    Empty,
    /// The device took a datagram, and it is off the ring.
    Sent,
    /// The device did not take it: still in the ring.
    Failed,
}

pub struct Netconsole {
    log: IrqSpinLock<Log>,

    /* Written once by `setup`, before `enabled` says there is anything to
     * read. */
    dst_ip: AtomicU32,
    dst_port: AtomicU16,
    src_port: AtomicU16,
    /// nctail=N: bytes of backlog to keep when the link first comes up,
    /// 0 to keep all of it.
    tail_keep: AtomicUsize,
    backlog_trimmed: AtomicBool,

    /// Never dropped under the lock: giving a task back waits for it.
    task: IrqSpinLock<Option<TaskHandle>>,
    /// The drain task's id, so its own messages are not captured
    drain_id: AtomicUsize,
    enabled: AtomicBool,

    sent: AtomicUsize,
    tx_failed: AtomicUsize,
}

/// The one netconsole. A static, ring and all, rather than something made
/// on the heap: capture is armed from the kernel command line, which is long
/// before the page allocator exists -- and holding the boot log that happens
/// before then is the whole point. Its lock allocates nothing for the same
/// reason.
pub static NETCONSOLE: Netconsole = Netconsole {
    log: IrqSpinLock::new(Log {
        ring: Ring { buf: [0; RING_SIZE], head: 0, used: 0, dropped: 0, evicted: 0 },
        seq: 0,
        panic_backlog: 0,
        nic: None,
    }),
    dst_ip: AtomicU32::new(0),
    dst_port: AtomicU16::new(0),
    src_port: AtomicU16::new(0),
    tail_keep: AtomicUsize::new(0),
    backlog_trimmed: AtomicBool::new(false),
    task: IrqSpinLock::new(None),
    drain_id: AtomicUsize::new(0),
    enabled: AtomicBool::new(false),
    sent: AtomicUsize::new(0),
    tx_failed: AtomicUsize::new(0),
};

impl Netconsole {
    pub fn is_enabled(&self) -> bool {
        self.enabled.load(Ordering::Acquire)
    }

    /// The log, from the panic path: properly if the lock can be had, around
    /// it if not. A panic runs with interrupts off and the other CPUs on
    /// their way to a halt -- one of them may hold the lock and never release
    /// it, and the report must not wait for a lock that is never coming back.
    fn in_panic<R>(&self, work: impl FnOnce(&mut Log) -> R) -> R {
        match self.log.try_lock() {
            Some(mut log) => work(&mut log),
            /* The rest of the machine has been sent the halting IPI: nothing
             * else is running that could touch the log. */
            None => work(unsafe { self.log.steal() }),
        }
    }

    /// Arm capture from the kernel command line. Safe long before the network
    /// exists; primes the ring with what the log already holds, so lines
    /// traced before this point are not lost.
    pub fn setup(&'static self) -> bool {
        if self.is_enabled() {
            return false;
        }

        let (ip, port, tail_kb) = match kcore::net::netconsole_params() {
            Some(params) => params,
            None => return false,
        };

        /* A cap at or above the ring is the same as no cap at all */
        let tail_keep = match tail_kb * 1024 {
            bytes if bytes != 0 && bytes < RING_SIZE => bytes,
            _ => 0,
        };
        self.dst_ip.store(ip, Ordering::Relaxed);
        self.dst_port.store(port, Ordering::Relaxed);
        self.src_port.store(port, Ordering::Relaxed);
        self.tail_keep.store(tail_keep, Ordering::Relaxed);

        /* Everything traced before this point is still in the kernel log --
         * replay it into the ring so the collector sees the whole boot, not
         * just the tail. */
        kcore::net::replay_kernel_log(&mut |line: &[u8]| {
            self.log.lock().ring.append(&line[..line.len().min(MAX_RECORD)]);
        });

        self.enabled.store(true, Ordering::Release);
        klog!(0, "netconsole: capturing for {}.{}.{}.{}:{}, backlog cap {} bytes",
            (ip >> 24) & 0xFF, (ip >> 16) & 0xFF, (ip >> 8) & 0xFF, ip & 0xFF,
            port, tail_keep);
        true
    }

    /// Attach a device and start the drain task.
    pub fn start(&'static self, nic: Nic) -> bool {
        if !self.is_enabled() || self.task.lock().is_some() {
            return false;
        }

        self.log.lock().nic = Some(nic);

        let task = match kcore::task::spawn_for("netcon", self, Netconsole::run) {
            Some(task) => task,
            None => {
                self.log.lock().nic = None;
                return false;
            }
        };
        /* The id before it runs: `log` uses it to recognise, and skip, the
         * messages the transmit path itself produces. */
        self.drain_id.store(task.id(), Ordering::Release);
        *self.task.lock() = Some(task);

        /* Say it in the stream, not just in the counters: a backlog that
         * overflowed before the link came up makes a log that starts in the
         * middle, and nothing about it says so. */
        let dropped = self.log.lock().ring.dropped;
        if dropped != 0 {
            klog!(0, "netconsole: {} lines were dropped before the link came up", dropped);
        }

        klog!(0, "netconsole: started");
        true
    }

    pub fn stop(&self) {
        let task = self.task.lock().take();
        if let Some(task) = task {
            /* Said into the ring the drain flushes as it stops, so that the
             * collector can tell a log that ended here from a machine that
             * died: the last line it is sent. */
            klog!(0, "netconsole: stopping -- the last line sent");
            task.request_stop();
            drop(task);
        }
        self.drain_id.store(0, Ordering::Release);
        self.log.lock().nic = None;
    }

    /// The capture hook, called for every message the tracer produces and
    /// from the panic printer. Safe at any IRQ level.
    pub fn log(&self, text: &[u8]) {
        if !self.is_enabled() || text.is_empty() {
            return;
        }

        /* Skip whatever the drain task produces, IRQs taken on top of it
         * included: the transmit path traces, and capturing that would make
         * the loop generate its own work forever. Those lines still reach
         * the kernel log and the console. Asked without a complaint: this
         * runs wherever a line is traced or a panic printed, on stacks that
         * are no task's too -- x86's double fault's, a parked CPU's -- where
         * current_id()'s would be a panic inside the panic, and the report
         * would stop at its first line, before the netconsole had any of
         * it. */
        let drain = self.drain_id.load(Ordering::Acquire);
        if drain != 0 && kcore::task::current_id_or_none() == drain {
            return;
        }

        let text = &text[..text.len().min(MAX_RECORD)];

        if kcore::klog::panic_active() {
            self.in_panic(|log| log.ring.append(text));
            return;
        }

        self.log.lock().ring.append(text);
    }

    /// One datagram: the header, then the text already placed after it in
    /// `packet`. Only a datagram the device took gets a number -- the caller
    /// moves `seq` on when this says it went -- so a gap in the sequence at
    /// the collector means the network lost it.
    fn send_batch(&self, nic: &Nic, packet: &mut [u8; DGRAM_MAX], text_len: usize, seq: u32)
        -> bool
    {
        if text_len == 0 {
            return false;
        }
        let arp = match abi::arp_table() {
            Some(arp) => arp,
            None => return false,
        };

        packet[..4].copy_from_slice(&MAGIC);
        packet[4..8].copy_from_slice(&seq.to_le_bytes());

        udp::send(nic, arp,
            self.dst_ip.load(Ordering::Relaxed), self.dst_port.load(Ordering::Relaxed),
            nic.ip(), self.src_port.load(Ordering::Relaxed),
            &packet[..DGRAM_HDR + text_len])
    }

    /// What send_batch sends, to an Ethernet address already known: nothing
    /// asked of ARP, nothing waited for -- the panic's.
    fn send_batch_to(&self, nic: &Nic, dst_mac: &Mac, packet: &mut [u8; DGRAM_MAX], text_len: usize, seq: u32)
        -> bool
    {
        if text_len == 0 {
            return false;
        }

        packet[..4].copy_from_slice(&MAGIC);
        packet[4..8].copy_from_slice(&seq.to_le_bytes());

        udp::send_to(nic, dst_mac,
            self.dst_ip.load(Ordering::Relaxed), self.dst_port.load(Ordering::Relaxed),
            nic.ip(), self.src_port.load(Ordering::Relaxed),
            &packet[..DGRAM_HDR + text_len])
    }

    /// The next datagram of what the ring holds, sent and taken off it.
    fn send_next(&self, nic: &Nic, packet: &mut [u8; DGRAM_MAX]) -> Next {
        let (len, consumed, evicted, seq) = {
            let log = self.log.lock();
            let (len, consumed) = log.ring.peek_batch(&mut packet[DGRAM_HDR..]);
            (len, consumed, log.ring.evicted, log.seq)
        };

        if len == 0 {
            return Next::Empty;
        }

        if !self.send_batch(nic, packet, len, seq) {
            /* The records are still in the ring. On a machine whose only
             * console is this one, consuming them first turned any
             * transmit hiccup into a silent blackout: the loop has no
             * sleep while the ring is not empty, so it shredded the whole
             * backlog at full speed, and every line traced afterwards
             * with it. */
            self.tx_failed.fetch_add(1, Ordering::Relaxed);
            return Next::Failed;
        }
        self.sent.fetch_add(1, Ordering::Relaxed);

        let mut log = self.log.lock();
        log.seq = seq.wrapping_add(1);
        /* An append may have evicted from the head while the lock was down:
         * what was just sent is then partly or wholly gone already. */
        log.ring.pop_sent(consumed, evicted);
        Next::Sent
    }

    /// Told to stop -- on the way down, after the modules and the
    /// filesystems have gone -- the drain sends what the ring still holds
    /// first: the halt's own lines, the last a collector will have of this
    /// boot, which a stop that left them in the ring lost every time. A
    /// datagram at a time, as the loop sends them, up to `STOP_FLUSH_MAX`,
    /// and not past one the device would not take: the halt waits for this.
    fn flush_on_stop(&self, packet: &mut [u8; DGRAM_MAX]) {
        let attached = self.log.lock().nic;
        let nic = match attached {
            Some(nic) if nic.ip() != 0 => nic,
            _ => return,
        };
        for _ in 0..STOP_FLUSH_MAX {
            match self.send_next(&nic, packet) {
                Next::Sent => kcore::task::sleep_ms(SEND_PACE_MS),
                Next::Empty | Next::Failed => return,
            }
        }
    }

    fn run(&'static self) {
        /* The datagram being built is this task's own: filled under the lock
         * and sent with it down, since a send may wait on ARP. */
        let mut packet = [0u8; DGRAM_MAX];

        while !kcore::task::stopping() {
            /* No address yet -- DHCP still running, or no static one set:
             * keep buffering, the backlog goes out as soon as there is one.
             * The device is read under the lock and the lock let go of before
             * anything else: a guard in a `match`'s scrutinee lives to the
             * end of the match, and this one slept here, 200 ms at a time,
             * with the log's lock held and interrupts off -- every line any
             * CPU traced meanwhile spinning on it. */
            let attached = self.log.lock().nic;
            let nic = match attached {
                Some(nic) if nic.ip() != 0 => nic,
                _ => {
                    kcore::task::sleep_ms(NO_LINK_POLL_MS);
                    continue;
                }
            };

            self.trim_backlog_once();

            match self.send_next(&nic, &mut packet) {
                Next::Empty => kcore::task::sleep_ms(IDLE_POLL_MS),
                Next::Failed => kcore::task::sleep_ms(TX_RETRY_MS),
                Next::Sent => kcore::task::sleep_ms(SEND_PACE_MS),
            }
        }

        self.flush_on_stop(&mut packet);
    }

    /// The first moment there is anywhere to send to. With `nctail=N` the
    /// boot log queued behind this point is cut down to the newest N KiB: on
    /// a machine that wedges seconds later, the whole network it will ever
    /// get goes on the lines nearest the wedge instead of on the head of the
    /// log, which is the part already understood.
    fn trim_backlog_once(&self) {
        if self.backlog_trimmed.load(Ordering::Acquire) {
            return;
        }

        let keep = self.tail_keep.load(Ordering::Relaxed);
        let trimmed = {
            let mut log = self.log.lock();
            let before = log.ring.dropped;
            if keep != 0 {
                let used = log.ring.used;
                log.ring.trim_head(used, keep);
            }
            log.ring.dropped - before
        };
        self.backlog_trimmed.store(true, Ordering::Release);

        if trimmed == 0 {
            return;
        }

        /* This one line has to reach the collector, and `log` drops whatever
         * the drain task produces -- so it goes into the ring by hand, ahead
         * of the backlog it is explaining. Every other drain-task message is
         * suppressed for a good reason; this one is emitted exactly once,
         * and it is the difference between a log that starts in the middle
         * and a log that says why. */
        let mut msg = [0u8; MAX_RECORD];
        let len = format_trimmed(&mut msg, trimmed, keep);
        self.log.lock().ring.append(&msg[..len]);

        klog!(0, "netconsole: link up, dropped {} backlog msgs over the {} byte cap",
            trimmed, keep);
    }

    /// Called once a panic has started, before anything is printed:
    /// remembers how much undrained backlog sits in front of the report.
    pub fn panic_mark(&self) {
        if !self.is_enabled() {
            return;
        }
        self.in_panic(|log| log.panic_backlog = log.ring.used);
    }

    /// A best-effort drain from panic context, and only when the collector is
    /// already in the ARP cache -- with the other CPUs halted nothing would
    /// ever deliver a reply, so resolving would just burn the panic.
    pub fn panic_flush(&self) {
        if !self.is_enabled() {
            return;
        }
        let nic = match self.in_panic(|log| log.nic) {
            Some(nic) if nic.ip() != 0 => nic,
            _ => return,
        };

        /* The next hop's address as the cache has it, however old: the
         * report cannot wait for ARP -- a resolution sleeps -- and an entry
         * past its five minutes, the machine idle meanwhile, kept a
         * deadman's report on Newton off the network (lookup). */
        let arp = match abi::arp_table() {
            Some(arp) => arp,
            None => return,
        };
        let dst_ip = self.dst_ip.load(Ordering::Relaxed);
        let dst_mac = match arp::link_mac(&nic, dst_ip).or_else(|| arp.known(&nic, nic.route_ip(dst_ip))) {
            Some(mac) => mac,
            None => return,
        };

        /* The report is at the tail, behind whatever the drain task had not
         * shipped. A machine that dies just after DHCP has the entire boot
         * log in front of it -- far more than this will carry -- so the old
         * end of that backlog goes, keeping a little for context. */
        self.in_panic(|log| {
            let backlog = log.panic_backlog.min(log.ring.used);
            log.ring.trim_head(backlog, PANIC_BACKLOG_KEEP);
        });

        let mut packet = [0u8; DGRAM_MAX];
        let mut failures = 0;
        for _ in 0..PANIC_MAX_PACKETS {
            let (len, consumed, evicted, seq) = self.in_panic(|log| {
                let (len, consumed) = log.ring.peek_batch(&mut packet[DGRAM_HDR..]);
                (len, consumed, log.ring.evicted, log.seq)
            });
            if len == 0 {
                break;
            }

            if self.send_batch_to(&nic, &dst_mac, &mut packet, len, seq) {
                self.sent.fetch_add(1, Ordering::Relaxed);
                /* What the send traced on the way may have filled the ring
                 * and evicted from its head. */
                self.in_panic(|log| {
                    log.seq = seq.wrapping_add(1);
                    log.ring.pop_sent(consumed, evicted);
                });
                failures = 0;
                continue;
            }

            /* Retry the same datagram: a transmit ring that is only full
             * drains while this spins. Give up before the report is spent on
             * a dead one. */
            self.tx_failed.fetch_add(1, Ordering::Relaxed);
            failures += 1;
            if failures >= PANIC_MAX_TX_RETRIES {
                break;
            }
        }
    }

    /// What the `netconsole` command reports.
    pub fn stats(&self) -> Stats {
        let log = self.log.lock();
        Stats {
            enabled: self.is_enabled() as u32,
            dst_ip: self.dst_ip.load(Ordering::Relaxed),
            dst_port: self.dst_port.load(Ordering::Relaxed),
            src_port: self.src_port.load(Ordering::Relaxed),
            attached: log.nic.is_some() as u32,
            used: log.ring.used,
            capacity: RING_SIZE,
            dropped: log.ring.dropped,
            sent: self.sent.load(Ordering::Relaxed),
            tx_failed: self.tx_failed.load(Ordering::Relaxed),
            seq: log.seq,
            tail_keep: self.tail_keep.load(Ordering::Relaxed),
            trimmed: self.backlog_trimmed.load(Ordering::Acquire) as u32,
        }
    }
}

/// What the `netconsole` command prints.
pub struct Stats {
    pub enabled: u32,
    pub dst_ip: u32,
    pub dst_port: u16,
    pub src_port: u16,
    pub attached: u32,
    pub used: usize,
    pub capacity: usize,
    pub dropped: usize,
    pub sent: usize,
    pub tx_failed: usize,
    pub seq: u32,
    pub tail_keep: usize,
    pub trimmed: u32,
}

/// "netconsole: link up, dropped N backlog msgs over the M byte cap\n",
/// written by hand because this runs where a formatter's allocation would
/// not be welcome.
fn format_trimmed(out: &mut [u8], dropped: usize, keep: usize) -> usize {
    let mut at = put(out, 0, b"netconsole: link up, dropped ");
    at = put_num(out, at, dropped as u64);
    at = put(out, at, b" backlog msgs over the ");
    at = put_num(out, at, keep as u64);
    at = put(out, at, b" byte cap\n");
    at
}

fn put(out: &mut [u8], at: usize, bytes: &[u8]) -> usize {
    let take = bytes.len().min(out.len().saturating_sub(at));
    out[at..at + take].copy_from_slice(&bytes[..take]);
    at + take
}

fn put_num(out: &mut [u8], at: usize, mut value: u64) -> usize {
    let mut digits = [0u8; 20];
    let mut n = digits.len();
    loop {
        n -= 1;
        digits[n] = b'0' + (value % 10) as u8;
        value /= 10;
        if value == 0 {
            break;
        }
    }
    put(out, at, &digits[n..])
}
