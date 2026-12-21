//! Bulk TCP storage reserved while the driver still has its boot NUMA
//! preference. Only physically verified pages enter the cache. With no
//! suitable cache, or when it is full, use the normal fallible heap path.
use alloc::{boxed::Box, vec::Vec};
use core::fmt::Write;
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use kcore::{cmd::Output, consts::PAGE_SIZE, dma, klog, numa, once::Once};
use kcore::sync::{PreemptSpinGuard, PreemptSpinLock};

const SIZE: usize = super::BULK_SIZES[0];
const PART: usize = 16 * 1024;
const _: () = assert!(SIZE % PART == 0 && PART % PAGE_SIZE == 0);
const MAX_WINDOWS: usize = 16;
static POOLS: [Once<Vec<Window>>; 16] = [const { Once::new() }; 16];
static USE_LOCAL: AtomicBool = AtomicBool::new(true);
static HITS: AtomicUsize = AtomicUsize::new(0);
static MISSES: AtomicUsize = AtomicUsize::new(0);
static SPLIT_READS: AtomicUsize = AtomicUsize::new(0);

type Part = PreemptSpinLock<dma::DmaBuffer>;

struct Window {
    taken: AtomicBool,
    parts: Vec<Part>,
}

fn allocate(size: usize) -> Option<Box<[u8]>> {
    let mut bytes = Vec::new();
    bytes.try_reserve_exact(size).ok()?;
    bytes.resize(size, 0);
    Some(bytes.into_boxed_slice())
}

impl Window {
    fn new(node: usize) -> Option<Self> {
        let mut parts = Vec::new();
        parts.try_reserve_exact(SIZE / PART).ok()?;
        for _ in 0..SIZE / PART {
            // The heap can hand back blocks from before the boot
            // preference was set. Request fresh contiguous pages as
            // for the ring itself. No device sees this memory.
            let Some(bytes) = dma::DmaBuffer::new(PART / PAGE_SIZE) else {
                klog!(0, "tcp: no free {} KiB run for node {}", PART / 1024, node);
                return None;
            };
            if bytes.len() != PART || bytes.phys() == 0 {
                return None;
            }
            for i in 0..bytes.pages() {
                let actual = numa::phys_node(bytes.phys() + (i * PAGE_SIZE) as u64);
                if actual != node {
                    klog!(0, "tcp: wanted node {}, got node {} for bulk buffer", node, actual);
                    return None;
                }
            }
            parts.push(PreemptSpinLock::new(bytes));
        }
        Some(Self { taken: AtomicBool::new(false), parts })
    }
}

/// Called once a physical driver can identify the node of its RX queue.
/// Two ports on a card share one bounded reserve. No allocation under a
/// connection or driver lock. Leave at least 99% of free RAM to the host.
pub(super) fn prepare(node: usize) {
    let Some(pool) = POOLS.get(node) else { return };
    if pool.get().is_some() || node >= numa::node_count() {
        return;
    }
    let Some(info) = numa::node_info(node) else { return };
    let count = MAX_WINDOWS.min(info.free_pages as usize / (SIZE / PAGE_SIZE * 128));
    let mut windows = Vec::new();
    if count == 0 || windows.try_reserve_exact(count).is_err() {
        return;
    }
    for _ in 0..count {
        let Some(window) = Window::new(node) else { break };
        windows.push(window);
    }
    klog!(0, "tcp: node {} reserved {}/{} bulk windows of {} KiB", node, windows.len(), count, SIZE / 1024);
    if !windows.is_empty() {
        let _ = pool.set(windows);
    }
}

pub(super) fn show(out: &mut Output) {
    let _ = writeln!(out, "local={} hits={} fallback={} split_reads={}",
        usize::from(USE_LOCAL.load(Ordering::Relaxed)), HITS.load(Ordering::Relaxed),
        MISSES.load(Ordering::Relaxed), SPLIT_READS.load(Ordering::Relaxed));
    for (node, pool) in POOLS.iter().enumerate() {
        if let Some(windows) = pool.get() {
            let held = windows.iter().filter(|w| w.taken.load(Ordering::Relaxed)).count();
            let _ = writeln!(out, "node={} verified={} in_use={} bytes_each={}", node, windows.len(), held, SIZE);
        }
    }
}

pub(super) fn enable(use_local: bool) {
    USE_LOCAL.store(use_local, Ordering::Relaxed);
}

/// A wider window borrows multiple adjacent entries of the existing
/// node-local pool. No larger heap or physically contiguous run is needed.
pub(super) struct Lease(&'static [Window]);

impl Lease {
    fn take(windows: &'static [Window], count: usize) -> Option<Self> {
        'candidate: for group in windows.chunks_exact(count) {
            for (i, w) in group.iter().enumerate() {
                if w.taken.compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed).is_err() {
                    // Only the prefix belongs to this attempt.
                    drop(Lease(&group[..i]));
                    continue 'candidate;
                }
            }
            // An old reader may still be copying a committed part. Its
            // guard remains valid independently of the connection lease.
            for w in group {
                for part in &w.parts { part.lock().as_mut_slice().fill(0); }
            }
            return Some(Self(group));
        }
        None
    }

    fn len(&self) -> usize { self.0.len() * SIZE }

    fn part(&self, at: usize) -> &'static Part {
        &self.0[at / SIZE].parts[(at % SIZE) / PART]
    }
}

pub(crate) struct Sizing {
    bytes: AtomicUsize,
    wide_rx: AtomicUsize,
    wide_tx: AtomicUsize,
    short: AtomicUsize,
}

impl Sizing {
    pub(crate) const fn new() -> Self {
        Self { bytes: AtomicUsize::new(SIZE), wide_rx: AtomicUsize::new(0),
               wide_tx: AtomicUsize::new(0), short: AtomicUsize::new(0) }
    }

    pub(super) fn target(&self) -> usize { self.bytes.load(Ordering::Relaxed) }

    pub(super) fn record(&self, send: bool, target: usize, actual: usize) {
        if actual < target { self.short.fetch_add(1, Ordering::Relaxed); }
        if actual > SIZE {
            let count = if send { &self.wide_tx } else { &self.wide_rx };
            count.fetch_add(1, Ordering::Relaxed);
        }
    }

    pub(crate) fn status(&self, mode: Option<&str>, out: &mut Output) {
        if let Some(mode) = mode {
            let size = match mode {
                "window=512" => SIZE,
                "window=1024" => SIZE * 2,
                "window=2048" => SIZE * 4,
                _ => return,
            };
            self.bytes.store(size, Ordering::Relaxed);
        }
        let _ = writeln!(out, "window_kib={} wide_rx={} wide_tx={} wide_short={}",
            self.target() / 1024, self.wide_rx.load(Ordering::Relaxed),
            self.wide_tx.load(Ordering::Relaxed), self.short.load(Ordering::Relaxed));
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        for w in self.0 { w.taken.store(false, Ordering::Release); }
    }
}

pub(super) enum Bytes {
    Heap(Box<[u8]>),
    Local(Lease),
}

impl Bytes {
    pub(super) fn new(size: usize, node: Option<usize>) -> Option<Self> {
        if size >= SIZE && USE_LOCAL.load(Ordering::Relaxed) {
            if let Some(windows) = node.and_then(|n| POOLS.get(n)).and_then(Once::get) {
                if let Some(lease) = Lease::take(windows, size / SIZE) {
                    HITS.fetch_add(1, Ordering::Relaxed);
                    return Some(Self::Local(lease));
                }
                if size == SIZE { MISSES.fetch_add(1, Ordering::Relaxed); }
            }
        }
        if size > SIZE { return None; }
        allocate(size).map(Self::Heap)
    }

    pub(super) fn len(&self) -> usize {
        match self {
            Self::Heap(bytes) => bytes.len(),
            Self::Local(lease) => lease.len(),
        }
    }

    /// Return the number of local window locks taken for this copy.
    pub(super) fn put(&mut self, mut at: usize, mut data: &[u8]) -> usize {
        let mut locks = 0;
        match self {
            Self::Heap(bytes) => bytes[at..at + data.len()].copy_from_slice(data),
            Self::Local(w) => while !data.is_empty() {
                let off = at % PART;
                let n = data.len().min(PART - off);
                w.part(at).lock().as_mut_slice()[off..off + n].copy_from_slice(&data[..n]);
                locks += 1;
                at += n;
                data = &data[n..];
            },
        }
        locks
    }

    /// Scatter an already checked GRO run into its final ring positions.
    /// Input segments can cross part boundaries. Hold just the current
    /// part and release it before going to the next, including at wrap.
    /// A heap window declines the whole run without consuming any input.
    pub(super) fn put_run<'a>(&mut self, mut at: usize, mut left: usize,
                              mut payloads: impl Iterator<Item = &'a [u8]>) -> Option<usize> {
        let Self::Local(w) = self else { return None };
        let size = w.len();
        assert!(at < size && left <= size);
        let mut src: &[u8] = &[];
        let mut locks = 0;
        while left != 0 {
            let off = at % PART;
            let n = left.min(PART - off);
            let mut part = w.part(at).lock();
            locks += 1;
            let mut dst = &mut part.as_mut_slice()[off..off + n];
            while !dst.is_empty() {
                if src.is_empty() {
                    src = payloads.next().expect("short GRO run");
                }
                let take = src.len().min(dst.len());
                dst[..take].copy_from_slice(&src[..take]);
                dst = &mut dst[take..];
                src = &src[take..];
            }
            left -= n;
            at = (at + n) % size;
        }
        assert!(src.is_empty() && payloads.next().is_none(), "long GRO run");
        Some(locks)
    }

    pub(super) fn get(&self, mut at: usize, mut data: &mut [u8]) {
        match self {
            Self::Heap(bytes) => data.copy_from_slice(&bytes[at..at + data.len()]),
            Self::Local(w) => while !data.is_empty() {
                let off = at % PART;
                let n = data.len().min(PART - off);
                data[..n].copy_from_slice(&w.part(at).lock().as_slice()[off..off + n]);
                at += n;
                data = &mut data[n..];
            },
        }
    }

    /// Take one part under Inner. The read consumes its bytes under
    /// Inner too, then copies with only this part locked. A writer which
    /// wraps, or a new connection reusing this window, must wait for the
    /// part. The reader never reacquires Inner while it holds a part.
    pub(super) fn reserve(&self, at: usize, available: usize) -> Option<Read> {
        let Self::Local(w) = self else { return None };
        let off = at % PART;
        Some(Read { part: w.part(at).lock(), off, len: available.min(PART - off) })
    }
}

pub(super) struct Read {
    part: PreemptSpinGuard<'static, dma::DmaBuffer>,
    off: usize,
    pub(super) len: usize,
}

impl Read {
    pub(super) fn copy(self, dst: &mut [u8]) {
        dst[..self.len].copy_from_slice(&self.part.as_slice()[self.off..self.off + self.len]);
        drop(self);
        SPLIT_READS.fetch_add(1, Ordering::Relaxed);
    }
}
