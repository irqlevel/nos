//! Task I/O. Only tasks started through run allocate channels. The parent
//! owns its terminal and services both directions while the child runs.
//! No terminal or caller-owned references are passed to the child.
use crate::consts::NS_PER_MS;
use crate::sync::{Event, Mutex};
use crate::time::{boot_time_ns, Duration};
use alloc::collections::VecDeque;
use alloc::sync::Arc;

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

    /// The child's identity before its first instruction and zero after join.
    fn child(&mut self, _id: usize) {}
}

/* What a command's output waits in on its way out, and the client's typing on
its way in: enough for either side to go on while the other catches up */
const OUT_ROOM: usize = 16 * 1024;
const TYPED_ROOM: usize = 4 * 1024;
/* What is moved at a time */
const OUT_CHUNK: usize = 2048;
const TYPED_CHUNK: usize = 256;
/* How long the session waits on the command before it tends the connection
-- output, or the command asking for typing, wakes it at once -- and for
how long it tends it then: a client's keepalive is answered within the two,
and output is never held up by the connection being tended */
const TEND_MS: u64 = 10;
const TEND_SLICE_MS: u64 = 1;

/// What passes between a session and the command it runs beside it.
struct Pipe<Q, A> {
    state: Mutex<PipeState<Q, A>>,
    /// Output, the command asking for typing, the command done.
    to_session: Event,
    /// Room for output, typing, the session over.
    to_command: Event,
}

struct PipeState<Q, A> {
    /// Never grown past `OUT_ROOM`, nor `typed` past `TYPED_ROOM`: both have
    /// their room from the start.
    out: VecDeque<u8>,
    typed: VecDeque<u8>,
    /// The command waits for typing.
    wants: bool,
    /// No more typing will come: the channel's EOF or close.
    closed: bool,
    /// The session is over: output goes nowhere, and a read ends.
    gone: bool,
    /// The command may run: its task is known to the session's entry, so
    /// that the server tells it for one of its own -- an `sshd stop` from
    /// it would wait for itself.
    go: bool,
    done: bool,
    request: Option<Q>,
    reply: Option<A>,
    /// The client's terminal, as the session last heard: what the command is
    /// told when it asks (`Output::terminal`).
    term: Option<Terminal>,
}

impl<Q, A> Pipe<Q, A> {
    fn new() -> Option<Self> {
        let mut out = VecDeque::new();
        out.try_reserve_exact(OUT_ROOM).ok()?;
        let mut typed = VecDeque::new();
        typed.try_reserve_exact(TYPED_ROOM).ok()?;
        Some(Pipe {
            state: Mutex::new(PipeState {
                out,
                typed,
                wants: false,
                closed: false,
                gone: false,
                go: false,
                done: false,
                term: None,
                request: None,
                reply: None,
            })?,
            to_session: Event::new()?,
            to_command: Event::new()?,
        })
    }
}

/// The command's side of the pipe, as the kernel's shell calls it.
pub struct Channels<Q = (), A = ()>(Arc<Pipe<Q, A>>);

impl<Q, A> Channels<Q, A> {
    pub fn disconnected(&self) -> bool {
        self.0.state.lock().gone
    }

    /// One synchronous request to the parent, for operations that need
    /// access to resources owned by the terminal session.
    pub fn request(&mut self, request: Q) -> Option<A> {
        self.0.state.lock().request = Some(request);
        self.0.to_session.signal();
        loop {
            {
                let mut state = self.0.state.lock();
                if let Some(reply) = state.reply.take() {
                    return Some(reply);
                }
                if state.gone {
                    return None;
                }
            }
            self.0.to_command.wait_for(Duration::from_millis(TEND_MS));
        }
    }
}

impl<Q, A> Io for Channels<Q, A> {
    fn write(&mut self, mut bytes: &[u8]) {
        while !bytes.is_empty() {
            let n = {
                let mut st = self.0.state.lock();
                if st.gone {
                    return;
                }
                let n = core::cmp::min(OUT_ROOM - st.out.len(), bytes.len());
                /* Within the room taken at the start: nothing allocates */
                st.out.extend(&bytes[..n]);
                n
            };
            if n == 0 {
                /* Full: until the session has taken some out -- looked at
                again a turn later, whatever the signal did */
                self.0.to_command.wait_for(Duration::from_millis(TEND_MS));
                continue;
            }
            self.0.to_session.signal();
            bytes = &bytes[n..];
        }
    }

    fn read(&mut self, buf: &mut [u8], timeout_ns: u64) -> Option<usize> {
        let deadline = boot_time_ns().saturating_add(timeout_ns);
        loop {
            {
                let mut st = self.0.state.lock();
                if !st.typed.is_empty() {
                    let n = core::cmp::min(buf.len(), st.typed.len());
                    for (b, t) in buf.iter_mut().zip(st.typed.drain(..n)) {
                        *b = t;
                    }
                    st.wants = false;
                    return Some(n);
                }
                if st.closed || st.gone {
                    st.wants = false;
                    return None;
                }
                let now = boot_time_ns();
                if buf.is_empty() || now >= deadline {
                    st.wants = false;
                    return Some(0);
                }
                st.wants = true;
            }
            self.0.to_session.signal();
            let left = deadline.saturating_sub(boot_time_ns());
            self.0.to_command.wait_for(Duration::from_nanos(core::cmp::min(left, TEND_MS * NS_PER_MS)));
        }
    }

    fn terminal(&mut self) -> Option<Terminal> {
        self.0.state.lock().term
    }
}

/// Run a task with stdin and stdout. Drain stdout before waiting, even if
/// the child finished before the parent saw its last write.
pub fn run<C: Send + 'static>(name: &str, ctx: C, entry: fn(C, &mut Channels) -> u32, io: &mut dyn Io) -> Option<u32> {
    run_with(name, ctx, entry, io, |_, ()| ())
}

/// Like run with a typed request/reply channel, serviced only by the parent.
pub fn run_with<C, Q, A, I>(
    name: &str,
    ctx: C,
    entry: fn(C, &mut Channels<Q, A>) -> u32,
    io: &mut I,
    service: fn(&mut I, Q) -> A,
) -> Option<u32>
where
    C: Send + 'static,
    Q: Send + 'static,
    A: Send + 'static,
    I: Io + ?Sized,
{
    let pipe = Arc::new(Pipe::new()?);
    let task = super::spawn_with(name, (ctx, entry, Channels(pipe.clone())), |(ctx, entry, mut child)| {
        while !child.0.state.lock().go {
            child.0.to_command.wait_for(Duration::from_millis(TEND_MS));
        }
        let status = entry(ctx, &mut child);
        super::set_exit_code(status);
        child.0.state.lock().done = true;
        child.0.to_session.signal();
    })?;
    io.child(task.id());
    let initial = io.terminal();
    {
        let mut st = pipe.state.lock();
        st.term = initial;
        st.go = true;
    }
    pipe.to_command.signal();

    let mut chunk = [0u8; OUT_CHUNK];
    let mut typed = [0u8; TYPED_CHUNK];
    /* The session still has a client to write to */
    let mut open = true;
    loop {
        let (n, done, wants, room) = {
            let mut st = pipe.state.lock();
            let n = core::cmp::min(chunk.len(), st.out.len());
            for (c, b) in chunk.iter_mut().zip(st.out.drain(..n)) {
                *c = b;
            }
            (n, st.done, st.wants, TYPED_ROOM - st.typed.len())
        };
        if n > 0 {
            pipe.to_command.signal();
            if open {
                io.write(&chunk[..n]);
            }
            continue;
        }
        /* Done, and all it wrote gone out: set after its last write */
        if done {
            break;
        }
        if !open {
            pipe.to_session.wait_for(Duration::from_millis(TEND_MS));
            continue;
        }
        let request = pipe.state.lock().request.take();
        if let Some(request) = request {
            let reply = service(io, request);
            pipe.state.lock().reply = Some(reply);
            pipe.to_command.signal();
            continue;
        }
        if wants && room > 0 {
            let room = core::cmp::min(room, typed.len());
            let got = io.read(&mut typed[..room], TEND_MS * NS_PER_MS);
            /* A window-change taken in with the typing is the command's to
            know at once */
            let term = io.terminal();
            match got {
                Some(0) => pipe.state.lock().term = term,
                Some(k) => {
                    let k = k.min(room);
                    /* Within the room counted above: only this side adds */
                    let mut st = pipe.state.lock();
                    st.typed.extend(&typed[..k]);
                    st.term = term;
                    drop(st);
                    pipe.to_command.signal();
                }
                None => {
                    pipe.state.lock().closed = true;
                    pipe.to_command.signal();
                }
            }
            continue;
        }
        /* Nothing from the command: its output, or its asking for typing,
        ends the wait at once -- else a turn has passed quiet, and the
        connection is tended for a slice */
        if pipe.to_session.wait_for(Duration::from_millis(TEND_MS)) {
            continue;
        }
        if !io.idle(TEND_SLICE_MS) {
            /* The session is over; the command is not, and is waited for --
            its task is this module's code */
            open = false;
            pipe.state.lock().gone = true;
            pipe.to_command.signal();
        } else {
            let term = io.terminal();
            pipe.state.lock().term = term;
        }
    }
    /* Its task has returned, or is about to: the handle waits for it */
    let code = task.join();
    io.child(0);
    Some(code)
}
