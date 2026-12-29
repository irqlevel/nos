unsafe extern "C" {
    pub fn kernel_task_spawn(
        name: *const u8,
        name_len: usize,
        func: extern "C" fn(*mut u8),
        ctx: *mut u8,
    ) -> usize;
    pub fn kernel_task_spawn_near(
        name: *const u8,
        name_len: usize,
        func: extern "C" fn(*mut u8),
        ctx: *mut u8,
        cpu: u32,
    ) -> usize;
    pub fn kernel_task_spawn_on(
        name: *const u8,
        name_len: usize,
        func: extern "C" fn(*mut u8),
        ctx: *mut u8,
        affinity_mask: *const u64,
    ) -> usize;
    pub fn kernel_task_spawn_simd(
        name: *const u8,
        name_len: usize,
        func: extern "C" fn(*mut u8),
        ctx: *mut u8,
        mask: *const u64,
        profile: u32,
        status: *mut i32,
    ) -> usize;
    pub fn kernel_task_wait(handle: usize) -> u32;
    pub safe fn kernel_task_set_exit_code(code: u32);
    pub fn kernel_task_set_stopping(handle: usize);
    pub fn kernel_task_put(handle: usize);
    /// Whether the calling task has been asked to stop.
    pub safe fn kernel_task_stopping() -> i32;
    pub safe fn kernel_sleep_ns(ns: u64);
    pub safe fn kernel_task_yield_to_runnable();
    /// The calling task, as a handle from the spawn calls names it.
    pub safe fn kernel_task_current() -> usize;
    /// The same, but 0 rather than a complaint when the stack is not a
    /// task's -- for code that runs wherever it is called from.
    pub safe fn kernel_task_current_or_none() -> usize;
}

use crate::cmd::CmdTerminal;
use core::ffi::c_void;

pub type OutputFn = unsafe extern "C" fn(*mut c_void, *const u8, usize, bool);
pub type InputFn = unsafe extern "C" fn(*mut c_void, *mut u8, usize, u64) -> isize;
pub type TermFn = unsafe extern "C" fn(*mut c_void, *mut CmdTerminal) -> bool;
pub type IdleFn = unsafe extern "C" fn(*mut c_void, usize) -> bool;
pub type ChildFn = unsafe extern "C" fn(*mut c_void, usize);
/// Only the waiting child owns the storage, for this synchronous call.
/// Use slices of bytes across module boundaries, never Rust objects.
#[repr(C)]
pub struct SessionRequest {
    pub data: *const u8,
    pub len: usize,
    pub reply: *mut u8,
    pub capacity: usize,
    pub written: usize,
    pub status: u32,
    pub handled: bool,
    pub failed: bool,
}

pub type ServiceFn = unsafe extern "C" fn(*mut c_void, *mut c_void);

unsafe extern "C" {
    /// Synchronously lend the entry its argument and the parent its
    /// callbacks. Returns -1 before start or the full u32 exit code.
    pub fn kernel_task_run_stdio(
        name: *const u8, name_len: usize, func: extern "C" fn(*mut c_void), arg: *mut c_void,
        ctx: *mut c_void, output: OutputFn, input: InputFn, term: TermFn, idle: IdleFn,
        child: ChildFn, service: ServiceFn,
    ) -> isize;
    pub fn kernel_task_stdin(buf: *mut u8, len: usize, timeout_ns: u64) -> isize;
    pub fn kernel_task_write(buf: *const u8, len: usize, error: bool) -> bool;
    pub fn kernel_task_terminal(term: *mut CmdTerminal) -> bool;
    pub safe fn kernel_task_in_stdio_chain(id: usize) -> bool;
    pub safe fn kernel_task_disconnected() -> bool;
    pub fn kernel_task_request(message: *mut c_void) -> bool;
}
