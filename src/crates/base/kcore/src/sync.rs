use core::marker::PhantomData;
use core::sync::atomic::{AtomicBool, Ordering};
use ffi::sync;

/* Every lock here owns what it guards. `lock()` hands back a guard that
 * derefs to the data and releases on drop, so neither the access nor the
 * unlock is `unsafe` at a call site -- the one place that needs it is the
 * guard's own `Deref`, below, once per lock type.
 *
 * Guards are values: two may be held at once, and a function that takes a
 * lock on its caller's behalf returns the guard. The order they are dropped
 * in is free for a `Mutex`, a `PreemptSpinLock` and a `TryLock` -- a count,
 * or nothing, is all they give back -- and not for the two that save the
 * interrupt flag, a `SpinLock` and an `IrqSpinLock`: each puts back the flag
 * as it found it, so the one taken first, released first, turns interrupts
 * (and preemption) on under the other, and the other's release then leaves
 * them off. Those are released innermost first; the release of one that
 * finds interrupts on panics, naming it, rather than leave a deadlock for
 * the next interrupt that takes the lock (`kernel_irq_restore`).
 *
 * None of the guards but a `TryLock`'s is `Send`: a `Mutex`'s belongs to
 * the task that took it, and the spin locks' give back what they took of
 * this CPU -- its interrupt flag -- and of this task -- its preemption
 * count. A lock that guards nothing -- one that only serialises a stretch
 * of code -- is a lock over `()`. */

use core::cell::UnsafeCell;
use core::ops::{Deref, DerefMut};

/// The kernel's mutex: a taker that finds it held gives its CPU to any other
/// task that can run there, and spins only when none can (kernel/mutex.cpp)
/// -- so a mutex held across a long call costs its waiters' CPUs whatever
/// else they had to do. Task context only. It has no owner and checks none:
/// a second `lock` by its holder, or one made under a spinlock while the
/// holder is off its CPU, yield-spins for good with nothing to report it.
pub struct Mutex<T> {
    handle: usize,
    data: UnsafeCell<T>,
}

/* The mutex is what makes handing `&mut T` to one thread at a time sound. */
unsafe impl<T: Send> Send for Mutex<T> {}
unsafe impl<T: Send> Sync for Mutex<T> {}

impl<T> Mutex<T> {
    /// None when the kernel has no memory for one.
    pub fn new(data: T) -> Option<Self> {
        let h = sync::kernel_mutex_create();
        if h == 0 {
            None
        } else {
            Some(Self { handle: h, data: UnsafeCell::new(data) })
        }
    }

    pub fn lock(&self) -> MutexGuard<'_, T> {
        unsafe { sync::kernel_mutex_lock(self.handle) };
        MutexGuard { mutex: self, _not_send: PhantomData }
    }

    /// Task context. Take an idle mutex without yielding or waiting.
    pub fn try_lock(&self) -> Option<MutexGuard<'_, T>> {
        // SAFETY: the live mutex belongs to self. Only a successful
        // acquisition creates the guard that will release it.
        if unsafe { sync::kernel_mutex_try_lock(self.handle) } == 0 { return None; }
        Some(MutexGuard { mutex: self, _not_send: PhantomData })
    }
}

impl<T> Drop for Mutex<T> {
    fn drop(&mut self) {
        unsafe { sync::kernel_mutex_destroy(self.handle) };
    }
}

pub struct MutexGuard<'a, T> {
    mutex: &'a Mutex<T>,
    _not_send: PhantomData<*const ()>,
}

impl<T> Deref for MutexGuard<'_, T> {
    type Target = T;
    fn deref(&self) -> &T {
        unsafe { &*self.mutex.data.get() }
    }
}

impl<T> DerefMut for MutexGuard<'_, T> {
    fn deref_mut(&mut self) -> &mut T {
        unsafe { &mut *self.mutex.data.get() }
    }
}

impl<T> Drop for MutexGuard<'_, T> {
    fn drop(&mut self) {
        unsafe { sync::kernel_mutex_unlock(self.mutex.handle) };
    }
}

/// The kernel's spin lock: interrupts and preemption off while it is held.
/// The one to use unless it cannot be had -- see [`IrqSpinLock`].
pub struct SpinLock<T> {
    handle: usize,
    data: UnsafeCell<T>,
}

unsafe impl<T: Send> Send for SpinLock<T> {}
unsafe impl<T: Send> Sync for SpinLock<T> {}

impl<T> SpinLock<T> {
    /// None when the kernel has no memory for one.
    pub fn new(data: T) -> Option<Self> {
        let h = sync::kernel_spinlock_create();
        if h == 0 {
            None
        } else {
            Some(Self { handle: h, data: UnsafeCell::new(data) })
        }
    }

    pub fn lock(&self) -> SpinLockGuard<'_, T> {
        let flags = unsafe { sync::kernel_spinlock_lock(self.handle) };
        SpinLockGuard { lock: self, flags, _not_send: PhantomData }
    }
}

impl<T> Drop for SpinLock<T> {
    fn drop(&mut self) {
        unsafe { sync::kernel_spinlock_destroy(self.handle) };
    }
}

pub struct SpinLockGuard<'a, T> {
    lock: &'a SpinLock<T>,
    flags: u64,
    _not_send: PhantomData<*const ()>,
}

impl<T> Deref for SpinLockGuard<'_, T> {
    type Target = T;
    fn deref(&self) -> &T {
        unsafe { &*self.lock.data.get() }
    }
}

impl<T> DerefMut for SpinLockGuard<'_, T> {
    fn deref_mut(&mut self) -> &mut T {
        unsafe { &mut *self.lock.data.get() }
    }
}

impl<T> Drop for SpinLockGuard<'_, T> {
    fn drop(&mut self) {
        unsafe { sync::kernel_spinlock_unlock(self.lock.handle, self.flags) };
    }
}

pub struct WaitGroup {
    handle: usize,
}

impl WaitGroup {
    pub fn new() -> Option<Self> {
        let h = sync::kernel_waitgroup_create();
        if h == 0 { None } else { Some(Self { handle: h }) }
    }

    pub fn add(&self, delta: isize) {
        unsafe { sync::kernel_waitgroup_add(self.handle, delta) }
    }

    pub fn done(&self) {
        unsafe { sync::kernel_waitgroup_done(self.handle) }
    }

    pub fn wait(&self) {
        unsafe { sync::kernel_waitgroup_wait(self.handle) }
    }
}

impl Drop for WaitGroup {
    fn drop(&mut self) {
        unsafe { sync::kernel_waitgroup_destroy(self.handle) }
    }
}

/// One task waiting for others to have something for it (kernel/event.h):
/// `signal` from anywhere -- a hard IRQ handler included -- and the one task
/// that calls `wait` comes back once for every run of signals since it last
/// did. The waiter is out of the scheduler's walk until then rather than
/// spinning, and a signal that finds it blocked sends its CPU an IPI. Pin a
/// waiter whose wakeups have to be prompt: one moved to another CPU as it
/// blocks is woken at that CPU's next scheduling point instead.
pub struct Event {
    handle: usize,
}

/* The kernel's event is built to be signalled from every CPU */
unsafe impl Send for Event {}
unsafe impl Sync for Event {}

impl Event {
    pub fn new() -> Option<Self> {
        let h = sync::kernel_event_create();
        if h == 0 { None } else { Some(Self { handle: h }) }
    }

    /// Task context, one waiter at a time.
    pub fn wait(&self) {
        unsafe { sync::kernel_event_wait(self.handle) }
    }

    /// `wait`, for at most `timeout`: true when signalled, false when the
    /// time ran out first. Blocked either way -- the scheduler wakes the
    /// task at its deadline -- so a waiter costs its CPU nothing.
    pub fn wait_for(&self, timeout: crate::time::Duration) -> bool {
        unsafe { sync::kernel_event_wait_for(self.handle, timeout.as_nanos()) != 0 }
    }

    #[inline]
    pub fn signal(&self) {
        unsafe { sync::kernel_event_signal(self.handle) }
    }

    /// A signal looked for for up to `poll`, spinning on its CPU rather than
    /// blocking: true when one came -- taken, as `wait` takes it -- false
    /// when the time ran out. The waiter's call, task context: what one that
    /// expects its signal within microseconds makes before `wait_for`, so as
    /// not to pay a sleep and a wake for it.
    pub fn poll(&self, poll: crate::time::Duration) -> bool {
        unsafe { sync::kernel_event_poll(self.handle, poll.as_nanos()) != 0 }
    }

    /// The raw handle, for an owner that keeps the event for the life of the
    /// kernel and signals it from a `static` -- which is what `wait` and
    /// `signal` need, and what `Drop` must therefore never get.
    pub fn handle(&self) -> usize {
        self.handle
    }
}

impl Drop for Event {
    fn drop(&mut self) {
        unsafe { sync::kernel_event_destroy(self.handle) }
    }
}

/// How long a spin lock below is waited for before the wait is a panic that
/// names it: a holder that long has deadlocked, or died holding it. The
/// ten seconds of the kernel's own locks' watchdog (watchdog.cpp), which
/// walks the C++ locks alone: one of these -- an atomic flag -- it never
/// saw, and a deadlock on one was a CPU spinning with interrupts off that
/// nothing named, found, if at all, as another CPU's TLB shootdown gone
/// unanswered ten seconds later.
const SPIN_REPORT_NS: u64 = 10 * crate::consts::NS_PER_SEC;

/// Spins between two looks at the clock while a lock is waited for: the
/// look is a call, and the wait's alone -- a lock taken at the first try
/// pays nothing.
const SPINS_PER_LOOK: u32 = 1 << 12;

/// `held` taken: at once, or after spinning while another has it -- and a
/// panic naming the lock and where it was waited for, once that has lasted
/// `SPIN_REPORT_NS`.
#[inline]
#[track_caller]
fn take(held: &AtomicBool, kind: &'static str) {
    if !held.swap(true, Ordering::Acquire) {
        return;
    }
    spin(held, kind, core::panic::Location::caller());
}

#[cold]
#[inline(never)]
fn spin(held: &AtomicBool, kind: &'static str, at: &'static core::panic::Location<'static>) {
    let mut since: Option<u64> = None;
    let mut spins: u32 = 0;
    loop {
        core::hint::spin_loop();
        /* Looked at before it is swapped for: a waiter that writes the line
         * while it is held only takes it from the holder */
        if !held.load(Ordering::Relaxed) && !held.swap(true, Ordering::Acquire) {
            return;
        }
        spins = spins.wrapping_add(1);
        if spins % SPINS_PER_LOOK != 0 {
            continue;
        }
        let now = crate::time::boot_time_ns();
        match since {
            None => since = Some(now),
            Some(from) if now.saturating_sub(from) >= SPIN_REPORT_NS => {
                panic!("{} at {:p} held {} s and more, waited for at {}:{}", kind, held,
                       SPIN_REPORT_NS / crate::consts::NS_PER_SEC, at.file(), at.line());
            }
            Some(_) => {}
        }
    }
}

/// A spin lock made of an atomic flag, with interrupts and preemption off
/// while it is held.
///
/// [`SpinLock`] is the one to use -- it is the kernel's own, and it can be
/// held across the things kernel locks may be held across. This one exists
/// for the code that cannot have it: netconsole arms its capture ring from
/// the kernel command line, long before the page allocator can make anything,
/// and a lock that allocates is a lock it cannot have. Being `const`, it can
/// also live in a `static` rather than behind a pointer.
///
/// Nothing that sleeps may run while it is held, and nothing that takes
/// longer than a few hundred instructions: interrupts are off on this CPU.
/// A wait for it that lasts ten seconds is a panic naming it (`take`).
pub struct IrqSpinLock<T> {
    held: AtomicBool,
    data: UnsafeCell<T>,
}

unsafe impl<T: Send> Send for IrqSpinLock<T> {}
unsafe impl<T: Send> Sync for IrqSpinLock<T> {}

impl<T> IrqSpinLock<T> {
    pub const fn new(data: T) -> Self {
        Self { held: AtomicBool::new(false), data: UnsafeCell::new(data) }
    }

    #[track_caller]
    pub fn lock(&self) -> IrqSpinGuard<'_, T> {
        /* Interrupts off first: a CPU that takes an interrupt while holding
         * this, and whose handler takes it again, deadlocks against itself. */
        let flags = ffi::cpu::kernel_irq_save();
        take(&self.held, "an IrqSpinLock");
        IrqSpinGuard { lock: self, flags, _not_send: PhantomData }
    }

    /// One attempt, no spin: None when someone else has it. For the panic
    /// path, whose lock may be held by a CPU that is never going to release
    /// it.
    pub fn try_lock(&self) -> Option<IrqSpinGuard<'_, T>> {
        let flags = ffi::cpu::kernel_irq_save();
        if self.held.swap(true, Ordering::Acquire) {
            unsafe { ffi::cpu::kernel_irq_restore(flags) };
            None
        } else {
            Some(IrqSpinGuard { lock: self, flags, _not_send: PhantomData })
        }
    }

    /// The data, around the lock. For the panic path once `try_lock` has
    /// failed: every other CPU has been sent the halting IPI, and a lock one
    /// of them died holding must not keep the report from going out.
    ///
    /// # Safety
    /// Nothing else is running that could touch the data: the rest of the
    /// machine is stopped.
    #[allow(clippy::mut_from_ref)]
    pub unsafe fn steal(&self) -> &mut T {
        unsafe { &mut *self.data.get() }
    }
}

pub struct IrqSpinGuard<'a, T> {
    lock: &'a IrqSpinLock<T>,
    flags: usize,
    /// The flags are this CPU's and the preemption count this task's: the
    /// guard is dropped where it was taken.
    _not_send: PhantomData<*const ()>,
}

impl<T> Deref for IrqSpinGuard<'_, T> {
    type Target = T;
    fn deref(&self) -> &T {
        unsafe { &*self.lock.data.get() }
    }
}

impl<T> DerefMut for IrqSpinGuard<'_, T> {
    fn deref_mut(&mut self) -> &mut T {
        unsafe { &mut *self.lock.data.get() }
    }
}

impl<T> Drop for IrqSpinGuard<'_, T> {
    fn drop(&mut self) {
        self.lock.held.store(false, Ordering::Release);
        unsafe { ffi::cpu::kernel_irq_restore(self.flags) };
    }
}

/// A spin lock made of an atomic flag that holds preemption off while it is
/// taken -- as the kernel's own `RawSpinLock` does, by the task's count it
/// raised (`cpu::PreemptOff`): taken off a task stack it raises none, where
/// a plain preempt_disable was a BUG_ON -- in the shape Rust can put in a
/// `static`. A wait for it that lasts ten seconds is a panic naming it.
///
/// Interrupts stay **on**. That is what makes it the wrong lock for anything
/// a hard interrupt handler touches (use [`IrqSpinLock`] there) and the right
/// one for a pool with a lock per entry, where a holder may go on to do work
/// that must not run with interrupts off. The holder cannot be switched away,
/// so no other taker spins out a whole time slice.
///
/// Nothing that sleeps may run while it is held.
pub struct PreemptSpinLock<T> {
    held: AtomicBool,
    data: UnsafeCell<T>,
}

unsafe impl<T: Send> Send for PreemptSpinLock<T> {}
unsafe impl<T: Send> Sync for PreemptSpinLock<T> {}

impl<T> PreemptSpinLock<T> {
    pub const fn new(data: T) -> Self {
        Self { held: AtomicBool::new(false), data: UnsafeCell::new(data) }
    }

    #[track_caller]
    pub fn lock(&self) -> PreemptSpinGuard<'_, T> {
        let off = crate::cpu::PreemptOff::take();
        take(&self.held, "a PreemptSpinLock");
        PreemptSpinGuard { lock: self, _off: off }
    }
}

pub struct PreemptSpinGuard<'a, T> {
    lock: &'a PreemptSpinLock<T>,
    /// Preemption held off for the task that took it, given back after
    /// the lock is (a field's drop comes after the guard's own): the guard
    /// is not `Send`, as `PreemptOff` is not, and is dropped by that task.
    _off: crate::cpu::PreemptOff,
}

impl<T> Deref for PreemptSpinGuard<'_, T> {
    type Target = T;
    fn deref(&self) -> &T {
        unsafe { &*self.lock.data.get() }
    }
}

impl<T> DerefMut for PreemptSpinGuard<'_, T> {
    fn deref_mut(&mut self) -> &mut T {
        unsafe { &mut *self.lock.data.get() }
    }
}

impl<T> Drop for PreemptSpinGuard<'_, T> {
    fn drop(&mut self) {
        self.lock.held.store(false, Ordering::Release);
    }
}

/// A lock nobody ever waits for: `try_lock` takes it or says it is taken,
/// and that is all. For work that one caller at a time must do and that
/// anyone may start -- a log's writer, say, where losing the race costs
/// nothing because the winner does the loser's work too. The holder may
/// sleep: nothing spins on this, and neither interrupts nor preemption are
/// touched.
pub struct TryLock<T> {
    held: AtomicBool,
    data: UnsafeCell<T>,
}

unsafe impl<T: Send> Send for TryLock<T> {}
unsafe impl<T: Send> Sync for TryLock<T> {}

impl<T> TryLock<T> {
    pub const fn new(data: T) -> Self {
        Self { held: AtomicBool::new(false), data: UnsafeCell::new(data) }
    }

    pub fn try_lock(&self) -> Option<TryLockGuard<'_, T>> {
        if self.held.swap(true, Ordering::Acquire) {
            None
        } else {
            Some(TryLockGuard { lock: self, _borrow: PhantomData })
        }
    }

    /// The data, around the lock: the panic path's, as `IrqSpinLock::steal`.
    ///
    /// # Safety
    /// Nothing else is running that could touch the data: the rest of the
    /// machine is stopped.
    #[allow(clippy::mut_from_ref)]
    pub unsafe fn steal(&self) -> &mut T {
        unsafe { &mut *self.data.get() }
    }
}

/// Sharing the guard requires shareable data.
///
/// ```compile_fail
/// use core::cell::Cell;
/// use kcore::sync::TryLockGuard;
/// fn shared<T: Sync>() {}
/// shared::<TryLockGuard<'static, Cell<u32>>>();
/// ```
pub struct TryLockGuard<'a, T> {
    lock: &'a TryLock<T>,
    // Sharing the guard shares a reference to T through Deref.
    _borrow: PhantomData<&'a mut T>,
}

impl<T> Deref for TryLockGuard<'_, T> {
    type Target = T;
    fn deref(&self) -> &T {
        unsafe { &*self.lock.data.get() }
    }
}

impl<T> DerefMut for TryLockGuard<'_, T> {
    fn deref_mut(&mut self) -> &mut T {
        unsafe { &mut *self.lock.data.get() }
    }
}

impl<T> Drop for TryLockGuard<'_, T> {
    fn drop(&mut self) {
        self.lock.held.store(false, Ordering::Release);
    }
}
