unsafe extern "C" {
    pub safe fn kernel_mutex_create() -> usize;
    pub fn kernel_mutex_destroy(handle: usize);
    pub fn kernel_mutex_lock(handle: usize);
    pub fn kernel_mutex_try_lock(handle: usize) -> i32;
    pub fn kernel_mutex_unlock(handle: usize);
    pub safe fn kernel_spinlock_create() -> usize;
    pub fn kernel_spinlock_destroy(handle: usize);
    pub fn kernel_spinlock_lock(handle: usize) -> u64;
    pub fn kernel_spinlock_unlock(handle: usize, flags: u64);
    pub safe fn kernel_waitgroup_create() -> usize;
    pub fn kernel_waitgroup_destroy(handle: usize);
    pub fn kernel_waitgroup_add(handle: usize, delta: isize);
    pub fn kernel_waitgroup_done(handle: usize);
    pub fn kernel_waitgroup_wait(handle: usize);
    pub safe fn kernel_event_create() -> usize;
    pub fn kernel_event_destroy(handle: usize);
    pub fn kernel_event_wait(handle: usize);
    /// Waits at most `timeout_ns`: 1 when signalled, 0 when the time ran
    /// out.
    pub fn kernel_event_wait_for(handle: usize, timeout_ns: u64) -> i32;
    pub fn kernel_event_signal(handle: usize);
    /// Spins up to `poll_ns` for a signal, the waiter's call: 1 when one
    /// came (taken), 0 when the time ran out.
    pub fn kernel_event_poll(handle: usize, poll_ns: u64) -> i32;
}
