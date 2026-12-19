unsafe extern "C" {
    pub safe fn kernel_get_cpu_id() -> u32;
    pub safe fn kernel_cpu_hardware_id(cpu: u32) -> u32;
    pub safe fn kernel_cpu_count() -> u32;
    pub fn kernel_cpu_online_mask(out: *mut u64);
    pub fn kernel_cpu_peers(cpu: u32, threads: *mut u64, l3: *mut u64, preferred: *mut u64);
    /// `handler(ctx)` on `cpu`, waited for: 1 when it ran there, 0 when it
    /// did not -- `cpu` out of range, not running, or closed to IPI work
    /// before it came. Task context: it waits.
    pub fn kernel_cpu_run_on(
        cpu: u32,
        handler: extern "C" fn(*mut u8),
        ctx: *mut u8,
    ) -> i32;
    /// An interrupt to `cpu`, now, waiting for nothing: from any context,
    /// interrupts off included. What makes a vCPU running a guest there
    /// leave it; any other CPU takes an interrupt with nothing to do, and a
    /// CPU not running, or not there, none.
    pub safe fn kernel_cpu_kick(cpu: u32);
    /// The posted-interrupt notification to `cpu`, from any context: a vCPU
    /// in its guest there takes what was posted for it without an exit;
    /// out of one it is an interrupt with nothing to do. Sent to the CPUs
    /// the kick is.
    pub safe fn kernel_cpu_notify(cpu: u32);
    /// The vector `kernel_cpu_notify` sends.
    pub safe fn kernel_posted_interrupt_vector() -> u8;
    /// Whether the CPU this runs on had split lock detection turned on at
    /// its bring-up -- x86 Intel parts that have it, unless splitlock=off:
    /// 1 or 0, whatever a step past a guest's split lock has done to the
    /// MSR since. Values only.
    pub safe fn kernel_split_lock_detect_here() -> u32;
    /// This CPU's split lock detection on (`on` 1) or off (0), where its
    /// bring-up turned it on: 1 when it has it, 0 -- nothing written --
    /// when not. A hypervisor's step past a guest's split lock, interrupts
    /// off, so that the CPU is the same at the off and the on. Values only.
    pub safe fn kernel_split_lock_detect_set(on: u32) -> u32;
    /// The CPU this runs on to take an interrupt from its own timer by
    /// `deadline_ns` on the boot clock, if it is not armed to fire sooner;
    /// nothing for a deadline past. From any context.
    pub safe fn kernel_cpu_timer_at(deadline_ns: u64);
    /// CPU `cpu` held at the performance preference (HWP's EPP 0) while
    /// its holds -- `hold` 1 -- outnumber its releases -- `hold` 0; the last
    /// release puts back the boot's (hwp_epp=). Task context: it waits for
    /// the IPI that writes the CPU's MSR. Nothing for a CPU not running or
    /// without HWP. Values only.
    pub safe fn kernel_cpu_performance(cpu: u32, hold: i32);
    /// CPU `cpu` held to wake quickly -- its idles out of the C-state between
    /// C1 and the deepest -- while its holds outnumber its releases, as a
    /// performance hold holds it too. Task context: it waits for the IPI
    /// that sets it on the CPU. Nothing for a CPU not running. Values only.
    pub safe fn kernel_cpu_latency(cpu: u32, hold: i32);
}

/* Interrupts and preemption off, and back on, for code that holds a lock of
   its own because it cannot allocate one. */
unsafe extern "C" {
    pub safe fn kernel_irq_save() -> usize;
    pub fn kernel_irq_restore(flags: usize);
}

/* Preemption off and back on, for a spin lock of the kernel's own kind. */
unsafe extern "C" {
    pub safe fn kernel_preempt_disable();
    pub fn kernel_preempt_enable();
    /// The same, for code that may run on a stack that is not a task's. The
    /// answer -- the task whose count went up, or 0 -- goes back to
    /// `kernel_preempt_enable_task`.
    pub safe fn kernel_preempt_disable_task() -> usize;
    pub fn kernel_preempt_enable_task(task: usize);
    /// Whether preemption is on at all yet: before it is, no task will ever
    /// be scheduled and work cannot be handed to one.
    pub safe fn kernel_preempt_is_on() -> i32;
    /// Whether the caller may wait: not with interrupts off, not off a task
    /// stack, and not with preemption disabled.
    pub safe fn kernel_preempt_can_block() -> i32;
    /// Whether interrupts are on for this CPU.
    pub safe fn kernel_interrupts_enabled() -> i32;
}
