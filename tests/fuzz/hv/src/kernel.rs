//! What the hypervisor's sources reach of the kernel (`kcore`), as the
//! fuzzer has it: constants, a clock the fuzzer moves, and the locks and the
//! event a vCPU waits on -- for one thread, which is all a run here has.

pub mod consts {
    pub const NS_PER_SEC: u64 = 1_000_000_000;
    pub const NS_PER_MS: u64 = 1_000_000;
    pub const NS_PER_US: u64 = 1_000;
    pub const PAGE_SIZE: usize = 4096;
    pub const MAX_CPUS: usize = 256;
}

/// The kernel's pool, as the switch asks it for a table of flows' seed and
/// the tunnel for its keys and its instance: a stream begun anew for every
/// input (`reset`), so that a seed makes the same run again -- bytes that
/// the guests' frames, which the fuzzer writes, know nothing of all the
/// same, and no two of the tunnel's keys alike.
pub mod random {
    use std::sync::atomic::{AtomicU64, Ordering};

    const START: u64 = 0x5A5A_1357_9BDF_2468;
    static STATE: AtomicU64 = AtomicU64::new(START);

    /// SplitMix64's next word.
    fn next() -> u64 {
        let s = STATE.fetch_add(0x9E37_79B9_7F4A_7C15, Ordering::Relaxed).wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = s;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    pub fn fill_random(buf: &mut [u8]) -> bool {
        for chunk in buf.chunks_mut(8) {
            let w = next().to_le_bytes();
            chunk.copy_from_slice(&w[..chunk.len()]);
        }
        true
    }

    pub fn random_u64() -> Option<u64> {
        Some(next())
    }

    /// The stream begun again: every input's.
    pub fn reset() {
        STATE.store(START, Ordering::Relaxed);
    }
}

pub mod numa {
    pub fn cpu_node(_: u32) -> usize { 0 }
    pub fn node_cpus(_: usize) -> crate::cpu::CpuSet { crate::cpu::online_mask() }
}

/// A kernel task as the tunnel's body reaches it: never run here -- the
/// target drives its steps itself -- so asked to stop at once.
pub mod task {
    // The model drives one CPU and owns the order of every packet.
    pub struct TaskHandle;
    impl TaskHandle {
        pub fn request_stop(&self) {}
    }
    pub fn spawn_on_with<C: Send + 'static>(
        _: &str, _: crate::cpu::CpuSet, _: C, _: fn(C),
    ) -> Option<TaskHandle> {
        panic!("one simulated CPU cannot start a tunnel pool")
    }

    pub fn stopping() -> bool {
        true
    }
    pub fn sleep_ms(_ms: u64) {}
}

/// The host's clock, as the devices read it: the fuzzer's to move, forward
/// only and by as much as it likes -- but no further than a host's clock
/// can go, nanoseconds since boot: a clock near 2^64 would make findings of
/// sums no host will ever do. Each read moves it on a little too, as time
/// passes while code runs: a loop that waits for the clock to reach a
/// point ends, as it would on a host, rather than hanging the fuzzer.
pub mod time {
    use std::cell::Cell;
    use std::sync::atomic::{AtomicU64, Ordering};
    /// One clock for every thread: a guest's vCPUs run on threads of their
    /// own, one at a time (`crate::vm`).
    static NOW: AtomicU64 = AtomicU64::new(START);
    thread_local! {
        /// Reads since a guest was last entered or a vCPU last waited.
        static IDLE_READS: Cell<u64> = const { Cell::new(0) };
    }
    /// That many reads with neither is a loop that neither runs the guest
    /// nor sleeps: on a host, a CPU spun for as long as it lasts.
    const SPIN_READS: u64 = 1_000_000;
    /// Where each iteration's clock starts: a machine up for a while.
    pub const START: u64 = 1_000_000_000_000;
    /// The latest it gets: a host up for 146 years.
    pub const END: u64 = 1 << 62;
    /// What a read of the clock costs, in time passed.
    const READ_NS: u64 = 50;

    /// `now` moved on by `ns`, as far as the clock goes.
    pub fn later(now: u64, ns: u64) -> u64 {
        now.saturating_add(ns).min(END)
    }

    /// What the clock says, without the read costing time or counting as a
    /// read: for the scheduler of the vCPUs' threads, which is no code of
    /// the host's.
    pub fn peek() -> u64 {
        NOW.load(Ordering::Relaxed)
    }

    /// The clock moved on to `t`, if it is short of it.
    pub fn reach(t: u64) {
        let now = NOW.load(Ordering::Relaxed);
        if t > now {
            NOW.store(t.min(END), Ordering::Relaxed);
        }
    }

    pub fn boot_time_ns() -> u64 {
        let reads = IDLE_READS.with(|r| {
            r.set(r.get() + 1);
            r.get()
        });
        if reads == SPIN_READS {
            panic!("a spin: the clock read {} times with no guest entered and no wait", reads);
        }
        let now = NOW.load(Ordering::Relaxed);
        NOW.store(later(now, READ_NS), Ordering::Relaxed);
        now
    }

    /// A guest entered, or a vCPU waited: not a spin.
    pub fn progressed() {
        IDLE_READS.with(|r| r.set(0));
    }
    pub fn wall_clock_secs() -> u64 {
        1_790_000_000
    }
    pub fn reset() {
        NOW.store(START, Ordering::Relaxed);
        progressed();
    }
    pub fn advance(ns: u64) {
        NOW.store(later(NOW.load(Ordering::Relaxed), ns), Ordering::Relaxed);
    }

    /// The cycle counter -- the TSC, a guest's as well -- as the fuzzer has
    /// it: a GHz from the clock's start, so a count is nanoseconds; read
    /// without the read costing time or counting as one.
    pub fn cycle_counter() -> u64 {
        NOW.load(Ordering::Relaxed)
    }
    pub fn cycle_counter_hz() -> Option<u64> {
        Some(crate::consts::NS_PER_SEC)
    }


    #[derive(Clone, Copy, Debug)]
    pub struct Duration(u64);

    impl Duration {
        pub fn from_nanos(ns: u64) -> Duration {
            Duration(ns)
        }
        pub fn from_millis(ms: u64) -> Duration {
            Duration(ms.saturating_mul(1_000_000))
        }
        pub fn as_nanos(&self) -> u64 {
            self.0
        }
    }
}

pub mod sync {
    use std::cell::{Cell, RefCell};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;

    thread_local! {
        /// The kernel's locks this thread holds.
        static HELD: Cell<u32> = const { Cell::new(0) };
        /// What a target has run just before a spin lock is taken
        /// (`before_lock`), and how many such locks are to go by first.
        static BEFORE_LOCK: RefCell<Option<(u32, Box<dyn FnOnce()>)>> = const { RefCell::new(None) };
    }

    /// How many of the kernel's locks this thread holds: none, where a vCPU
    /// enters its guest or waits to be woken -- another CPU wanting one
    /// would wait that long.
    pub fn held() -> u32 {
        HELD.with(|h| h.get())
    }

    /// `f` run once, just before the `n`th spin lock this thread takes from
    /// now with none held (0 the next): where the code under test has looked
    /// at something without the lock and is about to act on it with it --
    /// the moment another CPU's change lands in, which one thread never
    /// makes otherwise. `take_before_lock` hands it back if no such lock
    /// came.
    pub fn before_lock(n: u32, f: Box<dyn FnOnce()>) {
        BEFORE_LOCK.with(|b| *b.borrow_mut() = Some((n, f)));
    }

    pub fn take_before_lock() -> Option<Box<dyn FnOnce()>> {
        BEFORE_LOCK.with(|b| b.borrow_mut().take().map(|(_, f)| f))
    }

    /// A spin lock about to be taken: `before_lock`'s `f` run, if this is
    /// its lock -- with nothing held, so that it may take any.
    fn at_spin_lock() {
        if held() != 0 {
            return;
        }
        let due = BEFORE_LOCK.with(|b| {
            let mut b = b.borrow_mut();
            match b.as_mut() {
                Some((0, _)) => b.take().map(|(_, f)| f),
                Some((n, _)) => {
                    *n -= 1;
                    None
                }
                None => None,
            }
        });
        if let Some(f) = due {
            f();
        }
    }

    /// A lock that owns what it guards; `new` is fallible, as the kernel's is.
    pub struct Mutex<T>(std::sync::Mutex<T>);

    pub struct MutexGuard<'a, T>(std::sync::MutexGuard<'a, T>);

    impl<T> Mutex<T> {
        pub fn new(value: T) -> Option<Mutex<T>> {
            Some(Mutex(std::sync::Mutex::new(value)))
        }
        pub fn lock(&self) -> MutexGuard<'_, T> {
            /* A panic under the lock is a finding already; the lock is not
             * used again after one. */
            let guard = self.0.lock().unwrap_or_else(|e| e.into_inner());
            HELD.with(|h| h.set(h.get() + 1));
            MutexGuard(guard)
        }
    }

    impl<T> Drop for MutexGuard<'_, T> {
        fn drop(&mut self) {
            HELD.with(|h| h.set(h.get() - 1));
        }
    }

    impl<T> core::ops::Deref for MutexGuard<'_, T> {
        type Target = T;
        fn deref(&self) -> &T {
            &self.0
        }
    }

    impl<T> core::ops::DerefMut for MutexGuard<'_, T> {
        fn deref_mut(&mut self) -> &mut T {
            &mut self.0
        }
    }

    /// The spin locks, as their users see them: `SpinLock::new` fallible
    /// as the kernel's is, `IrqSpinLock::new` not; held, they count as the
    /// kernel's locks.
    pub struct SpinLock<T>(Mutex<T>);

    impl<T> SpinLock<T> {
        pub fn new(value: T) -> Option<SpinLock<T>> {
            Mutex::new(value).map(SpinLock)
        }
        pub fn lock(&self) -> MutexGuard<'_, T> {
            at_spin_lock();
            self.0.lock()
        }
    }

    pub struct IrqSpinLock<T>(Mutex<T>);

    impl<T> IrqSpinLock<T> {
        pub const fn new(value: T) -> IrqSpinLock<T> {
            IrqSpinLock(Mutex(std::sync::Mutex::new(value)))
        }
        pub fn lock(&self) -> MutexGuard<'_, T> {
            at_spin_lock();
            self.0.lock()
        }
    }

    /// What a vCPU's task waits on. A wait for a signal that has not come
    /// is the others' turn (`vm::sleep_until`) and the time passing that it
    /// waits for -- all of it the time passing, with one thread.
    pub struct Event {
        signalled: Arc<AtomicBool>,
    }

    impl Event {
        pub fn new() -> Option<Event> {
            Some(Event { signalled: Arc::new(AtomicBool::new(false)) })
        }
        pub fn signal(&self) {
            self.signalled.store(true, Ordering::Relaxed);
        }
        /// True when signalled; otherwise false, once the time has come.
        pub fn wait_for(&self, d: crate::time::Duration) -> bool {
            crate::time::progressed();
            invariant!(held() == 0, "a vCPU waits with {} of the kernel's locks held", held());
            if !self.signalled.load(Ordering::Relaxed) {
                crate::vm::check_nothing_posted();
            }
            if self.signalled.swap(false, Ordering::Relaxed) {
                return true;
            }
            let until = crate::time::later(crate::time::peek(), d.as_nanos());
            crate::vm::sleep_until(until, &self.signalled);
            if self.signalled.swap(false, Ordering::Relaxed) {
                return true;
            }
            crate::time::reach(until);
            false
        }
        pub fn wait(&self) {
            if !self.signalled.swap(false, Ordering::Relaxed) {
                panic!("a wait for good, with nothing to end it");
            }
        }
    }
}

pub mod dma {
    /// Never made here: only the VMCB's page is one, and no VMCB is.
    pub struct DmaBuffer(Vec<u8>);

    impl DmaBuffer {
        pub fn new(_pages: usize) -> Option<DmaBuffer> {
            None
        }
        pub fn phys(&self) -> u64 {
            0
        }
        pub fn as_mut_slice(&mut self) -> &mut [u8] {
            &mut self.0
        }
        pub fn as_pod<T: crate::pod::Pod>(&self) -> Option<&T> {
            None
        }
        pub fn as_pod_mut<T: crate::pod::Pod>(&mut self) -> Option<&mut T> {
            None
        }
    }
}

/// A shell command's output, as the net crate's commands write theirs.
pub mod cmd {
    #[derive(Default)]
    pub struct Output {
        pub text: String,
        pub status: u32,
    }

    impl Output {
        pub fn set_status(&mut self, status: u32) {
            self.status = status;
        }
    }

    impl core::fmt::Write for Output {
        fn write_str(&mut self, s: &str) -> core::fmt::Result {
            self.text.push_str(s);
            Ok(())
        }
    }
}

/// kcore's tracepoints, as hv's sites reach them: the payloads from kcore's
/// own list (`base/kcore/src/trace/events.rs`, `crate::trace_events` here),
/// built as the kernel's sites build them and handed to an `emit` that holds
/// each to what its description says it holds -- every enumeration's value
/// one it has a name for, every pad zero. A target says whether the events
/// are on, from its input, so that the sites build their payloads under the
/// overflow checks too, from values a guest chose.
pub mod trace {
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

    pub use crate::trace_events::*;

    static ON: AtomicBool = AtomicBool::new(false);
    static EMITTED: AtomicU64 = AtomicU64::new(0);
    /// What was emitted, while a target keeps it: the host whose code ran
    /// (`crate::ipc::current`), the event, its payload.
    static KEEP: AtomicBool = AtomicBool::new(false);
    static KEPT: std::sync::Mutex<Vec<(usize, &'static str, Vec<u8>)>> = std::sync::Mutex::new(Vec::new());
    /// The most kept at once.
    const KEPT_MAX: usize = 1 << 16;

    /// The records emitted from now on kept, or not; what was kept dropped.
    pub fn keep(on: bool) {
        KEEP.store(on, Ordering::Relaxed);
        KEPT.lock().unwrap_or_else(|e| e.into_inner()).clear();
    }

    /// What was kept since `keep`.
    pub fn take_kept() -> Vec<(usize, &'static str, Vec<u8>)> {
        core::mem::take(&mut *KEPT.lock().unwrap_or_else(|e| e.into_inner()))
    }

    /// The most a payload is: a ring's slot's (kernel/trace_ring.h).
    const PAYLOAD_BYTES: usize = 40;

    /// Every event on, or off: the target's to say.
    pub fn set_on(on: bool) {
        ON.store(on, Ordering::Relaxed);
    }

    pub fn on<E: Event>() -> bool {
        ON.load(Ordering::Relaxed)
    }

    pub fn emit<E: Event>(event: &E) {
        let bytes = crate::pod::bytes_of(event);
        invariant!(bytes.len() <= PAYLOAD_BYTES, "{}'s payload is {} bytes, past a slot's {}", E::NAME, bytes.len(),
                   PAYLOAD_BYTES);
        for f in E::FIELDS {
            let Some(field) = bytes.get(f.offset..f.offset + f.size) else {
                panic!("invariant: {}'s field {} past its payload", E::NAME, f.name);
            };
            if f.name.starts_with('_') {
                invariant!(field.iter().all(|&b| b == 0), "{}'s {} is not zero: {:?}", E::NAME, f.name, field);
            }
            if !f.names.is_empty() {
                invariant!(f.size == 1 && usize::from(field[0]) < f.names.len(),
                           "{}'s {} is {:?}, which none of its {} names is", E::NAME, f.name, field, f.names.len());
            }
        }
        EMITTED.fetch_add(1, Ordering::Relaxed);
        if KEEP.load(Ordering::Relaxed) {
            let mut kept = KEPT.lock().unwrap_or_else(|e| e.into_inner());
            if kept.len() < KEPT_MAX {
                kept.push((crate::ipc::current(), E::NAME, bytes.to_vec()));
            }
        }
    }

    pub struct VnetIoSpan {
        event: VnetIo,
        started: u64,
    }

    impl VnetIoSpan {
        pub fn new(stage: VnetIoStage, id: u64, bytes: u32, frames: u16, pair: u16, port: u8) -> Self {
            let started = if on::<VnetIo>() { crate::time::boot_time_ns() } else { 0 };
            Self {
                event: VnetIo { id, ns: 0, bytes, frames, pair, stage: stage as u8, port, _pad: [0; 2] },
                started,
            }
        }

        pub fn active(&self) -> bool {
            self.started != 0
        }

        pub fn set_id(&mut self, id: u64) {
            self.event.id = id;
        }

        pub fn set(&mut self, bytes: u32, frames: u16) {
            self.event.bytes = bytes;
            self.event.frames = frames;
        }
    }

    impl Drop for VnetIoSpan {
        fn drop(&mut self) {
            if !self.active() {
                return;
            }
            let elapsed = crate::time::boot_time_ns().saturating_sub(self.started);
            self.event.ns = u32::try_from(elapsed).unwrap_or(u32::MAX);
            emit(&self.event);
        }
    }

    /// The running task's pid: a vCPU's thread's, as far as a record cares.
    pub fn pid() -> u32 {
        1
    }

    /// Records emitted, for `HV_FUZZ_STATS`.
    pub fn emitted() -> u64 {
        EMITTED.load(Ordering::Relaxed)
    }
}
