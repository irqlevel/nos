use core::ffi::c_void;

/// A shell command's handler: the context it was registered with, the
/// arguments after the command's name, and the printer its output goes to.
pub type CmdHandler =
    unsafe extern "C" fn(ctx: *mut c_void, args: *const u8, args_len: usize, out: *mut c_void);

unsafe extern "C" {
    /// Adds a shell command. Returns a handle for `kernel_cmd_unregister`,
    /// or 0 when the name is taken or the table is full.
    pub fn kernel_cmd_register(
        name: *const u8,
        name_len: usize,
        help: *const u8,
        help_len: usize,
        handler: CmdHandler,
        ctx: *mut c_void,
    ) -> usize;

    /// Removes it, returning once no call of it is still running -- it
    /// sleeps until then, so only from a task, and never from the
    /// command's own handler.
    pub fn kernel_cmd_unregister(handle: usize);

    /// Writes to the printer a handler was given.
    pub fn kernel_printer_write(out: *mut c_void, buf: *const u8, len: usize);

    /// Reads what is typed at the command whose printer this is, up to
    /// `len` bytes, waiting up to `timeout_ns` for some: the count, 0 when
    /// the time passed with nothing, -1 when nobody can type there or no
    /// more will come. Sleeps: task context, no lock held.
    pub fn kernel_printer_read(out: *mut c_void, buf: *mut u8, len: usize, timeout_ns: u64) -> isize;

    /// The terminal of the person at the other end of the printer, into
    /// `term`: false, `term` untouched, where there is none -- the console,
    /// the UDP shell, /etc/rc, an SSH session without one. Takes a lock:
    /// task context, none held.
    pub fn kernel_printer_terminal(out: *mut c_void, term: *mut CmdTerminal) -> bool;
}

/// A terminal, as its client last said: its width in columns, its height in
/// rows (0 when it did not say), and how many times it has said they
/// changed.
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct CmdTerminal {
    pub cols: u32,
    pub rows: u32,
    pub changes: u32,
}

/// Where kernel_cmd_dispatch_io hands what a command prints: the ctx it was
/// given, and a piece of the output.
pub type CmdSink = unsafe extern "C" fn(ctx: *mut c_void, buf: *const u8, len: usize);

/// Where kernel_cmd_dispatch_io asks for what is typed while the command
/// runs: the ctx it was given, a buffer and its length, and how long to wait
/// for some -- answered as `kernel_printer_read` answers.
pub type CmdSource = unsafe extern "C" fn(ctx: *mut c_void, buf: *mut u8, len: usize, timeout_ns: u64) -> isize;

/// Where kernel_cmd_dispatch_io asks for the terminal the command runs on:
/// the ctx it was given and where to put it -- answered as
/// `kernel_printer_terminal` answers.
pub type CmdTerminalOf = unsafe extern "C" fn(ctx: *mut c_void, term: *mut CmdTerminal) -> bool;

unsafe extern "C" {
    /// Start a command task in the kernel, drain output on this caller and join it.
    pub fn kernel_cmd_dispatch(line: *const u8, len: usize, sink: CmdSink, ctx: *mut c_void) -> u32;

    /// Invoke a handler on the command task and return its exit code.
    /// The callbacks connect the task's two channels and its terminal.
    pub fn kernel_cmd_dispatch_io(
        line: *const u8,
        len: usize,
        sink: CmdSink,
        source: CmdSource,
        terminal: CmdTerminalOf,
        ctx: *mut c_void,
    ) -> u32;
}
