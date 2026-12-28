//! Task I/O. Only tasks started through run allocate channels. The parent
//! owns its terminal and services both directions while the child runs.
//! No terminal or caller-owned references are passed to the child.
use core::ffi::c_void;
use core::marker::PhantomData;
use ffi::{cmd::CmdTerminal, task};

/// A terminal, as its client last said: its width in columns and its height
/// in rows -- 0 where it did not say -- and how many times it has said they
/// changed. A command that draws on it draws everything again when that
/// count moves, even to the size it had: a terminal made smaller and then as
/// large again has lost what was on its screen.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Terminal {
    pub cols: u32,
    pub rows: u32,
    pub changes: u32,
}

/// What a session gives a command it runs: where its output goes, and what is
/// typed at it while it runs, for a command that asks (`Output::read_input`).
pub trait Io {
    fn write(&mut self, bytes: &[u8]);
    /// A terminal normally combines both streams. A pipe or transport
    /// that distinguishes them overrides this method.
    fn write_error(&mut self, bytes: &[u8]) { self.write(bytes); }

    /// Up to `buf.len()` bytes typed, waiting up to `timeout_ns` for some:
    /// `Some(0)` when the time passed with nothing, `None` when no more
    /// will come.
    fn read(&mut self, buf: &mut [u8], timeout_ns: u64) -> Option<usize>;
    /// The terminal typed at, for a command that asks (`Output::terminal`):
    /// `None` without one.
    fn terminal(&mut self) -> Option<Terminal> {
        None
    }

    /// While a task is quiet. False disconnects both directions.
    fn idle(&mut self, _timeout_ms: u64) -> bool {
        true
    }

    /// A bounded request from the child. Only an explicit relay can pass
    /// it up another level. An absent service is the default.
    fn request(&mut self, _data: &[u8], _reply: &mut [u8]) -> Option<Reply> { None }

    /// The child's identity before its first instruction and zero after join.
    fn child(&mut self, _id: usize) {}
}

/// True for the caller and any parent synchronously waiting on it via
/// run. A server must never join one of these tasks.
pub fn in_chain(id: usize) -> bool {
    task::kernel_task_in_stdio_chain(id)
}

/// Current task's stdin. None at EOF or without channels, Some(0) on
/// timeout. Like the output functions this may sleep.
pub fn stdin(buf: &mut [u8], timeout_ns: u64) -> Option<usize> {
    // SAFETY: the kernel borrows the destination only for this read.
    let n = unsafe { task::kernel_task_stdin(buf.as_mut_ptr(), buf.len(), timeout_ns) };
    usize::try_from(n).ok().map(|n| n.min(buf.len()))
}

/// False if the caller has no channels, cannot sleep or lost its reader.
#[must_use]
pub fn stdout(bytes: &[u8]) -> bool {
    // SAFETY: the kernel copies the bytes before returning.
    unsafe { task::kernel_task_write(bytes.as_ptr(), bytes.len(), false) }
}

/// Same contract as stdout, on the diagnostic stream.
#[must_use]
pub fn stderr(bytes: &[u8]) -> bool {
    // SAFETY: the kernel copies the bytes before returning.
    unsafe { task::kernel_task_write(bytes.as_ptr(), bytes.len(), true) }
}

pub fn terminal() -> Option<Terminal> {
    let mut t = CmdTerminal::default();
    // SAFETY: the kernel fills this local value synchronously.
    unsafe { task::kernel_task_terminal(&mut t) }
        .then_some(Terminal { cols: t.cols, rows: t.rows, changes: t.changes })
}

/// Success gives a status and byte count. A service failure gives the
/// length of the diagnostic and is distinct from a command's exit code.
pub type Reply = Result<(u32, usize), usize>;

/// Ask the parent of the calling task. No service lookup by task ID.
pub fn request(data: &[u8], reply: &mut [u8]) -> Option<Reply> {
    let mut m = task::SessionRequest {
        data: data.as_ptr(), len: data.len(), reply: reply.as_mut_ptr(), capacity: reply.len(),
        status: 0, written: 0, handled: false, failed: false,
    };
    // SAFETY: both slices live through the synchronous loan. The parent
    // returns the message before the child can resume, even on disconnect.
    if !unsafe { task::kernel_task_request(core::ptr::addr_of_mut!(m).cast()) } || !m.handled || m.written > reply.len() {
        return None;
    }
    Some(if m.failed { Err(m.written) } else { Ok((m.status, m.written)) })
}

pub fn disconnected() -> bool { task::kernel_task_disconnected() }

pub struct Channels(PhantomData<*mut ()>);

impl Channels {
    pub fn disconnected(&self) -> bool { disconnected() }
}

impl Io for Channels {
    fn write(&mut self, bytes: &[u8]) { let _ = stdout(bytes); }
    fn write_error(&mut self, bytes: &[u8]) { let _ = stderr(bytes); }
    fn read(&mut self, buf: &mut [u8], timeout_ns: u64) -> Option<usize> { stdin(buf, timeout_ns) }
    fn terminal(&mut self) -> Option<Terminal> { terminal() }
}

struct Start<C> {
    ctx: C,
    entry: fn(C, &mut Channels) -> u32,
}

struct Parent<'a, I: ?Sized> {
    io: &'a mut I,
}

/// Run a task with stdin, stdout and stderr. Drain both streams before
/// joining, even when the child already made its last write.
pub fn run<C: Send + 'static, I: Io + ?Sized>(
    name: &str, ctx: C, entry: fn(C, &mut Channels) -> u32, io: &mut I,
) -> Option<u32> {
    extern "C" fn start<C>(arg: *mut c_void) {
        // SAFETY: the parent lends its Option once, until this task exits.
        let slot = unsafe { &mut *arg.cast::<Option<Start<C>>>() };
        let Start { ctx, entry } = slot.take().expect("task started twice");
        super::set_exit_code(entry(ctx, &mut Channels(PhantomData)));
    }

    let mut slot = Some(Start { ctx, entry });
    let mut parent = Parent { io };
    // SAFETY: the kernel calls start once (or never on failure), exclusively
    // lending it slot. It invokes the other callbacks serially on this task
    // with parent. Neither pointer escapes the join. C is Send.
    let code = unsafe {
        task::kernel_task_run_stdio(
            name.as_ptr(), name.len(), start::<C>, core::ptr::addr_of_mut!(slot).cast(),
            core::ptr::addr_of_mut!(parent).cast(), output::<I>, input::<I>, term::<I>,
            idle::<I>, child::<I>, serve::<I>,
        )
    };
    u32::try_from(code).ok()
}

// Each callback borrows the same Parent for just one call. The kernel
// invokes them only on the parent task, never holding the channel lock.
unsafe extern "C" fn output<I: Io + ?Sized>(ctx: *mut c_void, buf: *const u8, len: usize, error: bool) {
    // SAFETY: run's Parent and the kernel's readable output chunk.
    let p = unsafe { &mut *ctx.cast::<Parent<I>>() };
    let bytes = unsafe { core::slice::from_raw_parts(buf, len) };
    if error { p.io.write_error(bytes); } else { p.io.write(bytes); }
}

unsafe extern "C" fn input<I: Io + ?Sized>(ctx: *mut c_void, buf: *mut u8, len: usize, ns: u64) -> isize {
    // SAFETY: the kernel lends the input storage exclusively until return.
    let p = unsafe { &mut *ctx.cast::<Parent<I>>() };
    let bytes = unsafe { core::slice::from_raw_parts_mut(buf, len) };
    p.io.read(bytes, ns).map_or(-1, |n| n.min(len) as isize)
}

unsafe extern "C" fn term<I: Io + ?Sized>(ctx: *mut c_void, out: *mut CmdTerminal) -> bool {
    // SAFETY: run's Parent and the kernel's writable terminal record.
    let p = unsafe { &mut *ctx.cast::<Parent<I>>() };
    let Some(t) = p.io.terminal() else { return false };
    unsafe { out.write(CmdTerminal { cols: t.cols, rows: t.rows, changes: t.changes }) };
    true
}

unsafe extern "C" fn idle<I: Io + ?Sized>(ctx: *mut c_void, ms: usize) -> bool {
    // SAFETY: run's Parent for this call.
    unsafe { &mut *ctx.cast::<Parent<I>>() }.io.idle(ms as u64)
}

unsafe extern "C" fn child<I: Io + ?Sized>(ctx: *mut c_void, id: usize) {
    // SAFETY: run's Parent for this call.
    unsafe { &mut *ctx.cast::<Parent<I>>() }.io.child(id);
}

unsafe extern "C" fn serve<I: Io + ?Sized>(ctx: *mut c_void, raw: *mut c_void) {
    // SAFETY: request() lent this record and the non-overlapping slices
    // until we return. The parent alone touches them during this callback.
    let p = unsafe { &mut *ctx.cast::<Parent<I>>() };
    let m = unsafe { &mut *raw.cast::<task::SessionRequest>() };
    let data = unsafe { core::slice::from_raw_parts(m.data, m.len) };
    let reply = unsafe { core::slice::from_raw_parts_mut(m.reply, m.capacity) };
    match p.io.request(data, reply) {
        Some(Ok((status, n))) => { m.status = status; m.written = n; }
        Some(Err(n)) => { m.failed = true; m.written = n; }
        None => return,
    }
    m.handled = true;
}
