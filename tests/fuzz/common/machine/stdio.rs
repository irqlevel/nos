//! Task streams on the simulated scheduler. Use a single synchronous slot
//! to force backpressure on every operation. Only the parent touches SSH.
use super::sched;
use core::ffi::c_void;
use ffi::{cmd::CmdTerminal, task};
use std::cell::RefCell;
use std::sync::{Arc, Mutex};

enum Call {
    Write(usize, usize, bool),
    Read(usize, usize, u64),
    Terminal(usize),
    Request(usize),
    Done,
}

struct Pipe {
    caller: usize,
    outer: Option<Arc<Pipe>>,
    parent: usize,
    child: usize,
    call: Mutex<Option<Call>>,
    result: Mutex<isize>,
    gone: Mutex<bool>,
}

thread_local! {
    static CURRENT: RefCell<Option<Arc<Pipe>>> = const { RefCell::new(None) };
}

fn ask(call: Call) -> isize {
    sched::harness(|| CURRENT.with(|slot| {
        let binding = slot.borrow();
        let Some(p) = binding.as_ref() else { return -1 };
        if *p.gone.lock().unwrap() { return -1; }
        *p.call.lock().unwrap() = Some(call);
        sched::event_signal(p.parent);
        assert!(sched::event_wait(p.child, u64::MAX));
        let answer = *p.result.lock().unwrap();
        answer
    }))
}

pub fn write(bytes: &[u8], error: bool) -> bool {
    ask(Call::Write(bytes.as_ptr() as usize, bytes.len(), error)) == 1
}

pub fn read(buf: &mut [u8], ns: u64) -> isize {
    ask(Call::Read(buf.as_mut_ptr() as usize, buf.len(), ns))
}

pub fn terminal() -> Option<CmdTerminal> {
    let mut t = CmdTerminal::default();
    (ask(Call::Terminal(core::ptr::addr_of_mut!(t) as usize)) == 1).then_some(t)
}

/// # Safety
/// The caller lends arg to func once and the session callbacks and ctx to
/// the parent until the join, as in Task::run_stdio.
#[no_mangle]
pub unsafe extern "C" fn kernel_task_run_stdio(
    name: *const u8, name_len: usize, func: extern "C" fn(*mut c_void), arg: *mut c_void,
    ctx: *mut c_void, output: task::OutputFn, input: task::InputFn, term: task::TermFn,
    idle: task::IdleFn, child: task::ChildFn, service: task::ServiceFn,
) -> isize {
    sched::harness(|| {
        // SAFETY: name is readable until this call returns.
        let name = String::from_utf8_lossy(unsafe { core::slice::from_raw_parts(name, name_len) });
        let p = Arc::new(Pipe {
            caller: sched::me(), outer: CURRENT.with(|s| s.borrow().clone()),
            parent: sched::event_create(), child: sched::event_create(), call: Mutex::new(None),
            result: Mutex::new(-1), gone: Mutex::new(false),
        });
        let other = p.clone();
        let arg = arg as usize;
        let id = sched::spawn(&name, sched::Kind::Kernel, super::next_cpu(), Box::new(move || {
            sched::harness(|| {
                assert!(sched::event_wait(other.child, u64::MAX));
                CURRENT.with(|s| s.replace(Some(other.clone())));
            });
            func(arg as *mut c_void);
            sched::harness(|| {
                CURRENT.with(|s| s.replace(None));
                *other.call.lock().unwrap() = Some(Call::Done);
                sched::event_signal(other.parent);
            });
        }));
        // SAFETY: all callbacks use the caller's context on this task.
        sched::kernel(|| unsafe { child(ctx, id) });
        sched::event_signal(p.child);
        loop {
            if !sched::event_wait(p.parent, sched::now().saturating_add(10_000_000)) {
                let gone = *p.gone.lock().unwrap();
                if !gone && !sched::kernel(|| unsafe { idle(ctx, 1) }) {
                    *p.gone.lock().unwrap() = true;
                }
                continue;
            }
            let call = p.call.lock().unwrap().take().unwrap();
            if matches!(call, Call::Done) { break; }
            // SAFETY: ask keeps every slice, terminal and message borrowed
            // until the child's event is signalled after its callback.
            let answer = if *p.gone.lock().unwrap() { -1 } else {
                sched::kernel(|| unsafe {
                    match call {
                        Call::Write(data, len, err) => { output(ctx, data as *const u8, len, err); 1 }
                        Call::Read(data, len, ns) => input(ctx, data as *mut u8, len, ns),
                        Call::Terminal(t) => term(ctx, t as *mut CmdTerminal) as isize,
                        Call::Request(m) => { service(ctx, m as *mut c_void); 1 }
                        Call::Done => unreachable!(),
                    }
                })
            };
            *p.result.lock().unwrap() = answer;
            sched::event_signal(p.child);
        }
        sched::join(id);
        let code = sched::exit_code(id);
        sched::kernel(|| unsafe { child(ctx, 0) });
        sched::put(id);
        sched::event_destroy(p.child);
        sched::event_destroy(p.parent);
        code as isize
    })
}

/// # Safety
/// The caller lends len writable bytes for the read.
#[no_mangle]
pub unsafe extern "C" fn kernel_task_stdin(buf: *mut u8, len: usize, ns: u64) -> isize {
    read(unsafe { core::slice::from_raw_parts_mut(buf, len) }, ns)
}

/// # Safety
/// The caller lends len readable bytes for the write.
#[no_mangle]
pub unsafe extern "C" fn kernel_task_write(buf: *const u8, len: usize, error: bool) -> bool {
    write(unsafe { core::slice::from_raw_parts(buf, len) }, error)
}

/// # Safety
/// The caller lends an output record.
#[no_mangle]
pub unsafe extern "C" fn kernel_task_terminal(out: *mut CmdTerminal) -> bool {
    let Some(t) = terminal() else { return false };
    unsafe { out.write(t) };
    true
}

#[no_mangle]
pub extern "C" fn kernel_task_in_stdio_chain(id: usize) -> bool {
    if sched::me() == id { return true; }
    CURRENT.with(|slot| {
        let binding = slot.borrow();
        let mut next = binding.as_deref();
        while let Some(pipe) = next {
            if pipe.caller == id { return true; }
            next = pipe.outer.as_deref();
        }
        false
    })
}

#[no_mangle]
pub extern "C" fn kernel_task_disconnected() -> bool {
    CURRENT.with(|s| s.borrow().as_ref().is_none_or(|p| *p.gone.lock().unwrap()))
}

/// # Safety
/// The message belongs to this task's request protocol.
#[no_mangle]
pub unsafe extern "C" fn kernel_task_request(message: *mut c_void) -> bool {
    ask(Call::Request(message as usize)) == 1
}
