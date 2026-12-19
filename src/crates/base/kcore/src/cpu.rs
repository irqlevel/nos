/* The most CPUs the kernel tracks is `consts::MAX_CPUS`, which is what a
 * per-CPU array is sized by. There used to be a second one here, at 8,
 * which no longer matched the kernel and which nothing used. */

pub use crate::cpu_set::CpuSet;

#[cfg(target_arch = "x86_64")]
pub mod x86;

/// Returns the logical index of the current CPU.
#[inline]
pub fn id() -> u32 {
    ffi::cpu::kernel_get_cpu_id()
}

/// Hint that the CPU will read this cache line soon. No load or DMA
/// ordering is implied. Other architectures can ignore the hint.
#[inline]
pub fn prefetch_read<T>(_address: *const T) {
    #[cfg(target_arch = "x86_64")]
    // PREFETCHT0 only hints at a cache fill. It never dereferences a
    // pointer in Rust, changes memory, or exposes the contents.
    unsafe {
        core::arch::asm!("prefetcht0 [{}]", in(reg) _address,
            options(nostack, preserves_flags, readonly));
    }
}

/// APIC ID for topology queries on x86. Tasks and IPIs take logical indices.
pub fn hardware_id(cpu: u32) -> u32 {
    ffi::cpu::kernel_cpu_hardware_id(cpu)
}

/// Logical CPU sets computed at boot. Both sharing sets include the
/// queried CPU when that level is known. Missing CPUs give empty sets.
#[derive(Default)]
pub struct Peers {
    pub threads: CpuSet,
    pub l3: CpuSet,
    pub preferred: CpuSet,
}

pub fn peers(cpu: u32) -> Peers {
    let mut p = Peers::default();
    // SAFETY: three disjoint, writable CPU sets, each four words.
    unsafe {
        ffi::cpu::kernel_cpu_peers(cpu, p.threads.0.as_mut_ptr(), p.l3.0.as_mut_ptr(),
            p.preferred.0.as_mut_ptr());
    }
    p
}

pub fn l3_siblings(cpu: u32) -> CpuSet {
    peers(cpu).l3
}

/// Returns the number of CPUs currently in the running state.
pub fn count() -> u32 {
    ffi::cpu::kernel_cpu_count()
}

/// Returns a bitmask of running CPUs (bit i = CPU i is running).
pub fn online_mask() -> CpuSet {
    let mut set = CpuSet::EMPTY;
    // The kernel fills exactly the four words of one CPU set.
    unsafe { ffi::cpu::kernel_cpu_online_mask(set.0.as_mut_ptr()) };
    set
}

/// A set of CPUs, a bit each, onto `out` as the shell writes one: runs,
/// `0-11,16-27`, and `none` for none.
pub fn write_runs(out: &mut dyn core::fmt::Write, mask: CpuSet) -> core::fmt::Result {
    if mask.is_empty() {
        return out.write_str("none");
    }
    let mut cpu = 0u32;
    let mut first = true;
    while cpu < crate::consts::MAX_CPUS as u32 {
        if !mask.contains(cpu as usize) {
            cpu += 1;
            continue;
        }
        let start = cpu;
        while cpu < crate::consts::MAX_CPUS as u32 && mask.contains(cpu as usize) {
            cpu += 1;
        }
        let sep = if first { "" } else { "," };
        first = false;
        if cpu - 1 == start {
            write!(out, "{}{}", sep, start)?;
        } else {
            write!(out, "{}{}-{}", sep, start, cpu - 1)?;
        }
    }
    Ok(())
}

/// Run `handler(ctx)` synchronously on the given CPU via IPI, blocking the
/// calling task until the remote CPU has: true when it ran there, false
/// when it did not -- `cpu` out of range, not running, or stopped taking
/// IPI work before this came -- and then whatever the handler was to do or
/// say is undone and unsaid.
pub fn run_on(cpu: u32, handler: extern "C" fn(*mut u8), ctx: *mut u8) -> bool {
    unsafe { ffi::cpu::kernel_cpu_run_on(cpu, handler, ctx) != 0 }
}

/// Run `f(arg)` on `cpu` and return once it has: `run_on` with the context a
/// reference the compiler checks rather than a word every call site casts
/// back by hand.
///
/// `arg` may be the caller's own stack, because `run_on` does not return
/// until the handler has run -- so the borrow outlives the call by
/// construction, and there is nothing to keep alive afterwards. `f` runs in
/// interrupt context on the far CPU: registers, atomics and IRQ-safe locks,
/// no sleeping and no allocating. Whatever it has to say comes back through
/// an atomic in `arg`.
/// True when `f` ran there, as `run_on` answers.
pub fn run_on_with<T: Sync>(cpu: u32, arg: &T, f: fn(&T)) -> bool {
    struct Call<'a, T> {
        arg: &'a T,
        f: fn(&T),
    }

    extern "C" fn trampoline<T: Sync>(raw: *mut u8) {
        /* The one made below, and reached only through the `run_on` this
         * function makes: it is alive for as long as that call. */
        let call = unsafe { &*(raw as *const Call<'_, T>) };
        (call.f)(call.arg);
    }

    let call = Call { arg, f };
    run_on(cpu, trampoline::<T>, &call as *const Call<'_, T> as *mut u8)
}

/// An interrupt to `cpu`, now, waiting for nothing -- `run_on`'s opposite:
/// from any context, interrupts off included, and nothing runs there but
/// the interrupt's own handler. What has a vCPU running a guest on that CPU
/// leave it, a physical interrupt ending the guest's turn. Nothing for a
/// `cpu` out of range.
#[inline]
pub fn kick(cpu: u32) {
    ffi::cpu::kernel_cpu_kick(cpu)
}

/// The notification of an interrupt posted for a vCPU running on `cpu`
/// (VT-x's posted interrupts): taken by the CPU in its guest without an
/// exit, and out of one an interrupt that only ends itself. From any
/// context; nothing for a `cpu` out of range.
#[inline]
pub fn notify(cpu: u32) {
    ffi::cpu::kernel_cpu_notify(cpu)
}

/// The vector [`notify`] sends: a VMCS's posted-interrupt notification
/// vector.
pub fn posted_interrupt_vector() -> u8 {
    ffi::cpu::kernel_posted_interrupt_vector()
}

/// Whether the CPU this runs on had split lock detection turned on at its
/// bring-up (x86 Intel parts that have it, unless `splitlock=off`): what
/// makes a guest's #AC there a split lock, not its own alignment check.
#[inline]
pub fn split_lock_detect_here() -> bool {
    ffi::cpu::kernel_split_lock_detect_here() != 0
}

/// This CPU's split lock detection on or off, where its bring-up turned it
/// on: whether it has it -- nothing written when not. Off for the one guest
/// instruction a hypervisor steps past a guest's split lock with, on again
/// at the exit, interrupts off throughout so that the CPU is the same. The
/// MSR is the core's: an SMT sibling goes without it meanwhile too.
#[inline]
pub fn split_lock_detect_set(on: bool) -> bool {
    ffi::cpu::kernel_split_lock_detect_set(u32::from(on)) != 0
}

/// This CPU's own timer to interrupt it by `deadline_ns` on the boot clock
/// ([`crate::time::boot_time_ns`]), if it is not armed to sooner: what takes
/// a vCPU out of its guest at its guest's next timer edge, rather than at
/// its next exit -- the host's tick, for a guest that computes without one.
/// Nothing for a deadline already past. From any context; the timer is this
/// CPU's, so a task that can move is served on the CPU it called from.
#[inline]
pub fn timer_at(deadline_ns: u64) {
    ffi::cpu::kernel_cpu_timer_at(deadline_ns)
}

extern "C" fn nothing(_ctx: *mut u8) {}

/// Returns once every running CPU has taken an interrupt since the call, so
/// an interrupt handler running anywhere when it was called has returned by
/// then: a handler runs with interrupts off, and the IPI this sends each CPU
/// is only taken after it. What makes it safe to free what a device's
/// completion callback may still have been touching on its way out. Task
/// context: it waits. A CPU that stopped between the look and the IPI runs
/// no handler any more, and is not waited for.
pub fn synchronize() {
    let mask = online_mask();
    for cpu in mask.iter() {
        let _ = run_on(cpu, nothing, core::ptr::null_mut());
    }
}

/// Interrupts and preemption off until `irq_restore`, and the flags to give
/// it back with.
///
/// For code that owns a per-CPU structure and needs nothing else: there is
/// no lock to take, because nothing else touches that CPU's slot. The order
/// matters -- reading the CPU id first and disabling after leaves a window
/// in which this task is preempted onto another CPU, and then two CPUs are
/// inside one per-CPU structure, which is not a per-CPU structure at all.
pub fn irq_save() -> usize {
    ffi::cpu::kernel_irq_save()
}

/// # Safety
/// `flags` came from `irq_save` on this CPU, and nothing since has restored
/// them.
pub unsafe fn irq_restore(flags: usize) {
    unsafe { ffi::cpu::kernel_irq_restore(flags) }
}

/// `work`, with interrupts and preemption off on this CPU for the whole of
/// it, handed the CPU that is.
///
/// The scoped form of `irq_save` and `irq_restore`, and the reason it is safe
/// where the pair is not: the flags never leave this function, so they
/// cannot be given back twice, on another CPU, or out of order with another
/// pair. For a step that has to find a CPU's state as it needs it and then
/// act on it with nothing in between -- no IPI to change the state, no
/// migration to change the CPU -- such as checking that a CPU's
/// virtualization extension is on and entering a guest there.
pub fn with_interrupts_off<R>(work: impl FnOnce(u32) -> R) -> R {
    let flags = irq_save();
    let result = work(id());
    /* The flags `irq_save` returned above, on this CPU: with interrupts and
     * preemption off, nothing moved this task elsewhere in between. */
    unsafe { irq_restore(flags) };
    result
}

/// Whether interrupts are on for this CPU.
///
/// What tells a caller it may release something whose free waits for every
/// other CPU to answer: with interrupts off it could not answer one itself,
/// and two such CPUs would wait on each other for good.
pub fn interrupts_enabled() -> bool {
    ffi::cpu::kernel_interrupts_enabled() != 0
}

/// Preemption off for the calling task for as long as this lives, and back
/// on when it is dropped. The count is the task's it was taken on, so the
/// guard keeps the task's word itself: nothing hands back a word that is no
/// task, another task's, or this one's twice -- which, handed to C++ as a
/// `Task*`, was a decrement at any address or inside another task's
/// spinlock section -- and, not `Send`, it is dropped by the task that
/// took it. Nothing to count when the stack is not a task's or preemption
/// is not on yet. Unlike `kernel_preempt_disable` and its pair this is safe
/// from the tracer's side and from an AP on its way up.
pub struct PreemptOff {
    /// The task the count was raised on, 0 for none: `take`'s alone.
    task: usize,
    _not_send: core::marker::PhantomData<*const ()>,
}

impl PreemptOff {
    #[inline]
    pub fn take() -> Self {
        Self { task: ffi::cpu::kernel_preempt_disable_task(), _not_send: core::marker::PhantomData }
    }
}

impl Drop for PreemptOff {
    #[inline]
    fn drop(&mut self) {
        /* `task` is what `kernel_preempt_disable_task` answered this
         * guard, given back once, by the task that took it: the guard is
         * made by `take` alone, is neither `Copy` nor `Send`, and drops
         * once. */
        unsafe { ffi::cpu::kernel_preempt_enable_task(self.task) }
    }
}

/// Whether preemption is on at all yet. Before it is, no task will ever be
/// scheduled: work cannot be handed to one, and whoever has it does it.
#[inline]
pub fn preempt_is_on() -> bool {
    ffi::cpu::kernel_preempt_is_on() != 0
}

/// Whether the caller may wait -- for a completion, or to be scheduled away.
/// Not with interrupts off, not off a task stack, and not under a spinlock.
#[inline]
pub fn preempt_can_block() -> bool {
    ffi::cpu::kernel_preempt_can_block() != 0
}

/// A CPU held at the performance preference -- HWP's EPP 0 -- for as long
/// as this lives: what a CPU a guest's vCPU or disk runs on asks while it
/// is theirs, so that its clock stays up through the idles between the
/// guest's ticks rather than drop and climb back at every wake. Holds of
/// one CPU are counted; the last let go puts back the boot's preference.
/// Nothing where the CPU has no HWP. Made and dropped in task context.
pub struct Performance {
    cpu: u32,
}

impl Performance {
    pub fn hold(cpu: u32) -> Self {
        ffi::cpu::kernel_cpu_performance(cpu, 1);
        Self { cpu }
    }
}

impl Drop for Performance {
    fn drop(&mut self) {
        ffi::cpu::kernel_cpu_performance(self.cpu, 0);
    }
}

/// A CPU held to wake quickly for as long as this lives: its idles kept out
/// of the C-state between C1 and the deepest, whose wake a guest's disk
/// would wait for at the first request after its task idled -- what the CPU
/// a guest's disk is served from asks while it is theirs. A `Performance`
/// hold holds a CPU so too. Holds of one CPU are counted. Made and dropped
/// in task context.
pub struct Latency {
    cpu: u32,
}

impl Latency {
    pub fn hold(cpu: u32) -> Self {
        ffi::cpu::kernel_cpu_latency(cpu, 1);
        Self { cpu }
    }
}

impl Drop for Latency {
    fn drop(&mut self) {
        ffi::cpu::kernel_cpu_latency(self.cpu, 0);
    }
}
