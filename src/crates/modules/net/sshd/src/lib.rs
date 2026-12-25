#![no_std]

//! sshd: an SSH server, as a module.
//!
//!     insmod /sshd.ko
//!     sshd allow ssh-ed25519 AAAA... me@laptop
//!     sshd start
//!     sshd
//!     sshd stop
//!
//! The protocol is the ssh crate's (src/crates/common/net/ssh); this is the kernel's side
//! of it: the port listened on, a task for each connection, the shell behind
//! a login, the files an SFTP client copies in and out (the sftp crate's
//! server over `kcore::fs`), the cipher's ChaCha20 and Poly1305 -- the
//! crypto crate's assembly -- and the two files a server keeps -- its host
//! key, /etc/ssh/ssh_host_ed25519_key, made on the first start, and the
//! keys allowed to log in, /etc/ssh/authorized_keys. docs/sshd.md has the
//! rest.

extern crate alloc;

mod deploy;

use alloc::boxed::Box;
use alloc::collections::VecDeque;
use alloc::format;
use alloc::string::{String, ToString};
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::fmt;
use core::fmt::Write;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use kcore::cmd::{Command, Output};
use kcore::error::Error;
use kcore::net::Nic;
use kcore::sync::{Event, Mutex};
use kcore::task::TaskHandle;
use kcore::tcp::{TcpListener, TcpStream, RECV_TIMEOUT};
use kcore::time::{boot_time_ns, Duration};
use ssh::{AuthorizedKey, Config, HostKey, Primitives, PublicKey};

const HELP: &str = "sshd [start [port] [nic=] | stop | allow <key> | deny <fp> | keys [reload]] - SSH server";
const _: () = assert!(HELP.len() <= kcore::cmd::HELP_MAX, "`help` would cut it short");

const USAGE: &str = "usage: sshd                     what it serves, and who is logged in\n\
                     \x20      sshd start [port] [nic=eth0]  serve (port 22 unless told)\n\
                     \x20      sshd stop\n\
                     \x20      sshd allow <ssh-ed25519 AAAA... [comment]>\n\
                     \x20      sshd deny <SHA256:...>\n\
                     \x20      sshd keys [reload]";

const DEFAULT_PORT: u16 = 22;
const DEFAULT_NIC: &str = "eth0";

/// Where a session's lines go -- who came, who logged in, how each ended,
/// what an SFTP copy did -- the network's file log, /logs/net.log, with
/// TCP's (docs/logs.md): a port 22 on the internet is knocked on all day,
/// and in the kernel log they crowded out everything else. What the server
/// itself does -- started, stopped, its keys -- stays in the kernel log.
static NET: kcore::logs::Log = kcore::logs::Log::new("net");

const ETC_DIR: &str = "/etc";
const SSH_DIR: &str = "/etc/ssh";
const HOST_KEY_PATH: &str = "/etc/ssh/ssh_host_ed25519_key";
const AUTHORIZED_KEYS_PATH: &str = "/etc/ssh/authorized_keys";
const HOST_KEY_COMMENT: &str = "nos sshd";
/* Larger than any key file, or list of keys, a person writes */
const HOST_KEY_FILE_MAX: usize = 8 * 1024;
const KEYS_FILE_MAX: usize = 64 * 1024;

/* Connections at once, and how many of them may still be logging in: a port
   22 on the internet is knocked on all day long, and what knocks must not
   crowd out the login that matters */
const MAX_SESSIONS: usize = 8;
const MAX_LOGGING_IN: usize = 4;
/* Connections the kernel holds for the port that the listener has not
   taken yet -- it takes each within a poll, and refuses what is past the
   limits above -- so a few more than log in at once: a flood of SYNs at
   port 22 costs the kernel's 64 connection slots no more than this */
const LISTEN_BACKLOG: usize = 8;
/* The longest wait for a connection, or on one, at a time: how soon a stop
   is noticed */
const POLL_MS: u64 = 250;
/// How long a session that got to a login waits for its client's FIN once
/// it is over, before closing its own end: the client closes first, and
/// keeps the TIME-WAIT itself.
const CLIENT_FIN_MS: u64 = 2000;
/* A client that takes none of what it is sent for this long -- its TCP
   window shut -- is not coming back for it, and its session is given up, as
   it is when it leaves its SSH window shut as long */
const SEND_STALL_NS: u64 = 5 * 60 * NS_PER_SEC;

const NS_PER_MS: u64 = 1_000_000;
const NS_PER_SEC: u64 = 1_000_000_000;

static CONFIG: Config<'static> = Config {
    software: "nos_sshd",
    banner: "nos -- `help` lists the commands, `exit` leaves\n",
    prompt: "$ ",
    login_grace_ms: 30_000,
    max_auth_tries: 6,
    keepalive_ms: 60_000,
    keepalive_max: 3,
    primitives: &Cryptogams,
};

/// The ssh crate's ChaCha20 and Poly1305: the crypto crate's, CRYPTOGAMS'
/// assembly in the kernel's SIMD sections -- its integer code where a
/// section cannot be had.
struct Cryptogams;

impl Primitives for Cryptogams {
    fn chacha20(&self, key: &[u8; 32], counter: &[u32; 4], data: &mut [u8]) {
        crypto::chacha20(key, counter, data);
    }

    fn poly1305(&self, key: &[u8; 32], data: &[u8]) -> [u8; 16] {
        crypto::poly1305(key, data)
    }
}

/* ------------------------------------------------------------------ */
/* The module and its command                                          */
/* ------------------------------------------------------------------ */

struct Sshd {
    _cmd: Command,
    _tools: Vec<Command>,
    state: Arc<State>,
}

impl kmod::Module for Sshd {
    /* Before the loader waits out a call of the command: the server's
       sessions told to stop, as a call whose output an SSH client is not
       taking gives up only once its session sees the stop */
    fn stop(&mut self) {
        tell_server_to_stop(&self.state);
    }
}

impl Drop for Sshd {
    fn drop(&mut self) {
        /* Again, before the fields go: an `sshd start` running as the unload
           began may have made a server after the stop, which the state's
           drop waits for */
        tell_server_to_stop(&self.state);
    }
}

/// The server's sessions and listener, if there is a server, told to stop:
/// not waited for.
fn tell_server_to_stop(state: &State) {
    state.server.with(|server| {
        if let Some(s) = server.as_ref() {
            s.shared.stop.store(true, Ordering::Release);
        }
    });
}

fn init() -> kcore::error::Result<Box<dyn kmod::Module>> {
    let state = Arc::new(State {
        server: Locked::new(None).ok_or(Error::NoMemory)?,
        keys: Arc::new(Locked::new(Vec::new()).ok_or(Error::NoMemory)?),
        files: Locked::new(()).ok_or(Error::NoMemory)?,
    });

    /* The keys as the file has them from the start, so that `keys`, `allow`
       and `deny` see what `start` will; what could not be taken goes to the
       log. Nothing else runs yet to race it for the file. */
    let mut notes = String::new();
    match load_keys(&state.keys, &mut notes) {
        Ok(count) => kcore::klog!(0, "sshd: {} authorized keys in {}", count, AUTHORIZED_KEYS_PATH),
        Err(problem) => kcore::klog!(0, "sshd: {}", problem),
    }
    for line in notes.lines() {
        kcore::klog!(0, "{}", line);
    }

    let st = state.clone();
    let cmd = Command::register("sshd", HELP, move |args, out| {
        if let Err(problem) = run(&st, args, out) {
            let _ = writeln!(out, "sshd: {}", problem);
        }
    })?;

    /* After the drop above sets the stop: the command goes, waiting out a
       call still running, and the server with the last reference to the
       state -- its drop waits for the listener and every session */
    Ok(Box::new(Sshd { _cmd: cmd, _tools: deploy::register()?, state }))
}

kmod::module!(name: "sshd", init: init);

/// A value behind a kernel mutex, which sleeps: never held while waiting
/// for a task, nor taken by anything such a task could be waiting in.
struct Locked<T>(Mutex<T>);

impl<T> Locked<T> {
    fn new(value: T) -> Option<Self> {
        Some(Self(Mutex::new(value)?))
    }

    fn with<R>(&self, f: impl FnOnce(&mut T) -> R) -> R {
        f(&mut self.0.lock())
    }
}

type Keys = Locked<Vec<AuthorizedKey>>;

/// The module's: the server while there is one, and the keys allowed in,
/// kept whether it runs or not -- `allow` and `keys` work either way.
struct State {
    server: Locked<Option<Server>>,
    keys: Arc<Keys>,
    /* Held through every change to the files -- the authorized keys read,
       changed and written back, the host key made -- which the console, the
       UDP shell and every session may ask for at once */
    files: Locked<()>,
}

fn run(state: &State, args: &str, out: &mut Output) -> Result<(), String> {
    let mut words = args.split_whitespace();
    match words.next() {
        None | Some("status") => {
            status(state, out);
            Ok(())
        }
        Some("start") => start(state, words, out),
        Some("stop") => stop(state, out),
        Some("allow") => {
            let line = args.trim_start().strip_prefix("allow").unwrap_or("").trim();
            allow(state, line, out)
        }
        Some("deny") => deny(state, words.next(), out),
        Some("keys") => match words.next() {
            None => {
                list_keys(state, out);
                Ok(())
            }
            Some("reload") => {
                let count = state.files.with(|_| load_keys(&state.keys, out))?;
                let _ = writeln!(out, "sshd: {} authorized keys, from {}", count, AUTHORIZED_KEYS_PATH);
                Ok(())
            }
            Some(other) => Err(format!("what is '{}'?\n{}", other, USAGE)),
        },
        Some(other) => Err(format!("what is '{}'?\n{}", other, USAGE)),
    }
}

fn start<'a>(state: &State, words: impl Iterator<Item = &'a str>, out: &mut Output) -> Result<(), String> {
    let mut port = DEFAULT_PORT;
    let mut nic_name = DEFAULT_NIC;
    for word in words {
        match word.split_once('=') {
            Some(("nic", v)) => nic_name = v,
            None => {
                port = match word.parse::<u16>() {
                    Ok(p) if p != 0 => p,
                    _ => return Err(format!("{}: not a TCP port", word)),
                }
            }
            _ => return Err(format!("what is '{}'?\n{}", word, USAGE)),
        }
    }

    if let Some(port) = state.server.with(|server| server.as_ref().map(|s| s.port)) {
        return Err(format!("serving port {} already -- sshd stop first", port));
    }
    let nic = Nic::find(nic_name).ok_or_else(|| format!("no network device {} -- `net` lists them", nic_name))?;

    let (host, keys) = state
        .files
        .with(|_| -> Result<(HostKey, usize), String> { Ok((load_host_key(out)?, load_keys(&state.keys, out)?)) })?;
    let fingerprint = host.public().fingerprint();
    /* Every connection on the slot's own 8 KiB each way -- what knocks on
       port 22 all day holds no more -- its window scaled for the bulk
       buffers a session that copies files is given (`KernelLink::bulk`) */
    let listener = TcpListener::bind_growable(&nic, port, LISTEN_BACKLOG)
        .map_err(|_| format!("cannot listen on TCP port {}: someone has it, or no connection slot is free", port))?;

    let shared = Arc::new(Shared {
        stop: AtomicBool::new(false),
        host,
        fingerprint: fingerprint.clone(),
        keys: state.keys.clone(),
        sessions: Locked::new(Vec::new()).ok_or_else(|| "no memory".to_string())?,
        next_id: AtomicU64::new(1),
        stats: Stats::default(),
    });

    let ctx = Box::into_raw(Box::new(ListenerCtx { shared: shared.clone(), listener })) as *mut u8;
    let task = match kcore::task::spawn_with_ctx("sshd", listener_main, ctx) {
        Some(task) => task,
        None => {
            drop(unsafe { Box::from_raw(ctx as *mut ListenerCtx) });
            return Err("could not start its task".to_string());
        }
    };
    let server = Server { port, nic: nic_name.to_string(), started: boot_time_ns(), shared, listener: Some(task) };

    /* Checked again where two starts cannot both get past it */
    let lost = state.server.with(|slot| {
        if slot.is_some() {
            Some(server)
        } else {
            *slot = Some(server);
            None
        }
    });
    if let Some(server) = lost {
        drop(server);
        return Err("started from somewhere else meanwhile".to_string());
    }

    kcore::klog!(0, "sshd: listening on port {}, host key {}", port, fingerprint);
    let _ = writeln!(
        out,
        "sshd: listening on port {} -- {} {} -- host key {} (ED25519), {} authorized keys",
        port,
        nic_name,
        Ip(nic.ip()),
        fingerprint,
        keys
    );
    if keys == 0 {
        let _ = writeln!(out, "sshd: nobody can log in yet -- sshd allow <the line of an ssh-ed25519 .pub file>");
    }
    Ok(())
}

fn stop(state: &State, out: &mut Output) -> Result<(), String> {
    /* From one of the server's own sessions the stop would wait for the
       very task it runs in */
    let me = kcore::task::current_id();
    let own = state.server.with(|server| {
        server.as_ref().map_or(false, |s| {
            s.shared.sessions.with(|v| v.iter().any(|e| e.task_id == me || e.command_id == me))
        })
    });
    if own {
        return Err("this session would wait for itself to end -- stop it from the console or the UDP shell, or rmmod sshd".to_string());
    }

    let server = state.server.with(|server| server.take()).ok_or_else(|| "not running".to_string())?;
    let port = server.port;
    /* Out of the lock: this waits for the listener and every session */
    drop(server);
    kcore::klog!(0, "sshd: stopped serving port {}", port);
    let _ = writeln!(out, "sshd: stopped serving port {}", port);
    Ok(())
}

fn status(state: &State, out: &mut Output) {
    /* Copied out under the locks, printed after: the output may be an SSH
       session's, and the client in no hurry to take it */
    let view = state.server.with(|server| {
        server.as_ref().map(|s| {
            let sessions: Vec<(Peer, u64, Option<String>)> = s.shared.sessions.with(|v| {
                v.iter().filter(|e| !e.done).map(|e| (e.peer, e.started, e.user.clone())).collect()
            });
            (s.port, s.nic.clone(), s.started, s.shared.fingerprint.clone(), s.shared.stats.snapshot(), sessions)
        })
    });
    let keys = state.keys.with(|keys| keys.len());

    let (port, nic, started, fingerprint, stats, sessions) = match view {
        Some(view) => view,
        None => {
            let _ = writeln!(out, "sshd: not running -- sshd start [port]; {} authorized keys", keys);
            return;
        }
    };

    let now = boot_time_ns();
    let ip = Nic::find(&nic).map_or(0, |n| n.ip());
    let _ = writeln!(
        out,
        "sshd: listening on port {} -- {} {} -- for {} s, host key {} (ED25519)",
        port,
        nic,
        Ip(ip),
        now.saturating_sub(started) / NS_PER_SEC,
        fingerprint
    );
    let _ = writeln!(
        out,
        "  {} authorized keys; connections {}, refused {}, logins {}, gone before a login {}",
        keys, stats[0], stats[1], stats[2], stats[3]
    );
    for (peer, since, user) in sessions {
        let secs = now.saturating_sub(since) / NS_PER_SEC;
        match user {
            Some(user) => {
                let _ = writeln!(out, "  {} from {}, {} s", user, peer, secs);
            }
            None => {
                let _ = writeln!(out, "  {} logging in, {} s", peer, secs);
            }
        }
    }
}

/* ------------------------------------------------------------------ */
/* Keys                                                                */
/* ------------------------------------------------------------------ */

/// The host key in its file, or a new one -- saved there for the next
/// start, if the filesystem takes it.
fn load_host_key(out: &mut Output) -> Result<HostKey, String> {
    match kcore::fs::read(HOST_KEY_PATH, HOST_KEY_FILE_MAX) {
        Ok(text) => HostKey::from_openssh(&text)
            .map_err(|why| format!("{}: {} -- move it out of the way and a new one is made", HOST_KEY_PATH, why)),
        Err(Error::NotFound) => {
            let mut seed = [0u8; 32];
            if !kcore::random::fill_random(&mut seed) {
                return Err("nothing from the random pool for a host key: it is not seeded yet".to_string());
            }
            let key = HostKey::from_seed(&seed);
            seed.fill(0);

            let check = kcore::random::random_u64().unwrap_or(0) as u32;
            let text = key.to_openssh(HOST_KEY_COMMENT, check);
            /* Created, never written over: a key file that is there after
               all -- the read above failed on a bad block, say -- is kept,
               and the start refused */
            let saved = kcore::fs::create_dir(ETC_DIR)
                .and_then(|_| kcore::fs::create_dir(SSH_DIR))
                .and_then(|_| kcore::fs::create(HOST_KEY_PATH, text.as_bytes()));
            let _ = match saved {
                Ok(()) => writeln!(out, "sshd: made a host key, {}", HOST_KEY_PATH),
                Err(Error::Busy) => {
                    return Err(format!(
                        "{} is there and could not be read -- try again, or move it out of the way",
                        HOST_KEY_PATH
                    ))
                }
                Err(_) => writeln!(
                    out,
                    "sshd: made a host key, and could not keep it in {}: it changes at the next start",
                    HOST_KEY_PATH
                ),
            };
            Ok(key)
        }
        Err(Error::InvalidValue) => Err(format!("{} is larger than any key file", HOST_KEY_PATH)),
        Err(e) => Err(format!("cannot read {}: {}", HOST_KEY_PATH, e)),
    }
}

/// The authorized_keys file as text, empty when there is none.
fn read_keys_file() -> Result<Vec<u8>, String> {
    match kcore::fs::read(AUTHORIZED_KEYS_PATH, KEYS_FILE_MAX) {
        Ok(text) => Ok(text),
        Err(Error::NotFound) => Ok(Vec::new()),
        Err(Error::InvalidValue) => Err(format!("{} is larger than {} KiB", AUTHORIZED_KEYS_PATH, KEYS_FILE_MAX / 1024)),
        Err(e) => Err(format!("cannot read {}: {}", AUTHORIZED_KEYS_PATH, e)),
    }
}

fn write_keys_file(text: &[u8]) -> Result<(), String> {
    kcore::fs::create_dir(ETC_DIR)
        .and_then(|_| kcore::fs::create_dir(SSH_DIR))
        .and_then(|_| kcore::fs::write(AUTHORIZED_KEYS_PATH, text))
        .map_err(|_| format!("cannot write {}", AUTHORIZED_KEYS_PATH))
}

/// Reads the authorized_keys file into `keys`, in place of what they were:
/// how many it took. A line it cannot take -- not text, not a key it knows
/// -- is said, and skipped, the rest taken. With the files lock held.
fn load_keys(keys: &Keys, out: &mut dyn Write) -> Result<usize, String> {
    let text = read_keys_file()?;

    let mut list: Vec<AuthorizedKey> = Vec::new();
    for (number, line) in text.split(|&b| b == b'\n').enumerate() {
        let parsed = match core::str::from_utf8(line) {
            Ok(line) => AuthorizedKey::parse(line),
            Err(_) => Err("not text"),
        };
        match parsed {
            Ok(Some(key)) => {
                if !list.iter().any(|k| k.key == key.key) {
                    list.push(key);
                }
            }
            Ok(None) => {}
            Err(why) => {
                let _ = writeln!(out, "sshd: {} line {}: {}, skipped", AUTHORIZED_KEYS_PATH, number + 1, why);
            }
        }
    }

    let count = list.len();
    let old = keys.with(|keys| core::mem::replace(keys, list));
    drop(old);
    Ok(count)
}

fn allow(state: &State, line: &str, out: &mut Output) -> Result<(), String> {
    let key = AuthorizedKey::parse(line)
        .map_err(|why| format!("{} -- give it the line of a .pub file: ssh-ed25519 AAAA... comment", why))?
        .ok_or_else(|| format!("which key?\n{}", USAGE))?;
    let fingerprint = key.key.fingerprint();

    /* The file read, added to and written back with the files lock held:
       two at once would each write the other's key away */
    state.files.with(|_| {
        if state.keys.with(|keys| keys.iter().any(|k| k.key == key.key)) {
            return Err(format!("{} is allowed already", fingerprint));
        }

        /* Into the file too, for the next start and the next boot */
        let mut text = read_keys_file()?;
        if !text.is_empty() && !text.ends_with(b"\n") {
            text.push(b'\n');
        }
        text.extend_from_slice(key.to_line().as_bytes());
        text.push(b'\n');
        let saved = write_keys_file(&text);

        let comment = key.comment.clone();
        state.keys.with(|keys| keys.push(key));
        match saved {
            Ok(()) => {
                let _ = writeln!(out, "sshd: allowed {} {}", fingerprint, comment);
            }
            Err(why) => {
                let _ = writeln!(out, "sshd: allowed {} {} until the next start: {}", fingerprint, comment, why);
            }
        }
        Ok(())
    })
}

fn deny(state: &State, which: Option<&str>, out: &mut Output) -> Result<(), String> {
    let which = which.ok_or_else(|| format!("which key? `sshd keys` shows their fingerprints\n{}", USAGE))?;

    state.files.with(|_| {
        let from_memory = state.keys.with(|keys| {
            let before = keys.len();
            keys.retain(|k| k.key.fingerprint() != which);
            before - keys.len()
        });

        /* And out of the file whatever the list in memory holds -- it is only
           ever what the file had, or less: every line but that key's, byte for
           byte, the ones that are not text or not keys included */
        let text = read_keys_file()?;
        let mut kept: Vec<u8> = Vec::with_capacity(text.len());
        let mut from_file = 0;
        for line in text.split_inclusive(|&b| b == b'\n') {
            let parsed = core::str::from_utf8(line).ok().and_then(|l| AuthorizedKey::parse(l).ok().flatten());
            if matches!(&parsed, Some(key) if key.key.fingerprint() == which) {
                from_file += 1;
                continue;
            }
            kept.extend_from_slice(line);
        }

        if from_memory == 0 && from_file == 0 {
            return Err(format!("no key {} -- `sshd keys` lists them", which));
        }
        if from_file != 0 {
            if let Err(why) = write_keys_file(&kept) {
                let _ = writeln!(out, "sshd: denied {} until the next start: {}", which, why);
                return Ok(());
            }
        }
        let _ = writeln!(out, "sshd: denied {}", which);
        Ok(())
    })
}

fn list_keys(state: &State, out: &mut Output) {
    let lines: Vec<String> =
        state.keys.with(|keys| keys.iter().map(|k| format!("{} {}", k.key.fingerprint(), k.comment)).collect());
    if lines.is_empty() {
        let _ = writeln!(out, "sshd: no authorized keys -- sshd allow <key>, or put them in {}", AUTHORIZED_KEYS_PATH);
    }
    for line in lines {
        let _ = writeln!(out, "{}", line);
    }
}

/* ------------------------------------------------------------------ */
/* The server: a listener task, and a task for each connection         */
/* ------------------------------------------------------------------ */

struct Server {
    port: u16,
    nic: String,
    started: u64,
    shared: Arc<Shared>,
    listener: Option<TaskHandle>,
}

impl Drop for Server {
    fn drop(&mut self) {
        /* The listener notices within a poll, closes the port -- which resets
           whoever connected and was not taken in yet -- and waits for every
           session, each of which notices at its next wait */
        self.shared.stop.store(true, Ordering::Release);
        drop(self.listener.take());
    }
}

/// What the listener and the sessions share.
struct Shared {
    stop: AtomicBool,
    host: HostKey,
    fingerprint: String,
    keys: Arc<Keys>,
    sessions: Locked<Vec<SessionInfo>>,
    next_id: AtomicU64,
    stats: Stats,
}

struct SessionInfo {
    id: u64,
    peer: Peer,
    started: u64,
    /// Who logged in; None while it is still logging in.
    user: Option<String>,
    /// Its task: the listener's to wait for.
    task: Option<TaskHandle>,
    /// The task, as kcore::task::current_id names it.
    task_id: usize,
    /// The task its command runs on, while one does (0 while none does):
    /// the session's as much as its own is.
    command_id: usize,
    /// It has returned, or is about to: the listener may wait for it.
    done: bool,
}

#[derive(Default)]
struct Stats {
    connections: AtomicU64,
    refused: AtomicU64,
    logins: AtomicU64,
    unauthenticated: AtomicU64,
}

impl Stats {
    fn snapshot(&self) -> [u64; 4] {
        [
            self.connections.load(Ordering::Relaxed),
            self.refused.load(Ordering::Relaxed),
            self.logins.load(Ordering::Relaxed),
            self.unauthenticated.load(Ordering::Relaxed),
        ]
    }
}

struct ListenerCtx {
    shared: Arc<Shared>,
    listener: TcpListener,
}

extern "C" fn listener_main(ctx: *mut u8) {
    let ctx = unsafe { Box::from_raw(ctx as *mut ListenerCtx) };
    let ListenerCtx { shared, listener } = *ctx;

    while !shared.stop.load(Ordering::Acquire) {
        reap(&shared);
        if let Some(stream) = listener.accept(POLL_MS) {
            admit(&shared, stream);
        }
    }

    /* Nobody else in: the port closes, and a connection past the kernel's
       handshake that was never taken in is reset */
    drop(listener);

    /* Every session sees the stop at its next wait; each is waited for out
       of the lock */
    let tasks: Vec<TaskHandle> =
        shared.sessions.with(|sessions| sessions.iter_mut().filter_map(|s| s.task.take()).collect());
    drop(tasks);
}

/// Waits for the sessions that have finished, out of the lock.
fn reap(shared: &Shared) {
    let finished: Vec<TaskHandle> = shared.sessions.with(|sessions| {
        let mut finished = Vec::new();
        sessions.retain_mut(|s| {
            if !s.done {
                return true;
            }
            if let Some(task) = s.task.take() {
                finished.push(task);
            }
            false
        });
        finished
    });
    drop(finished);
}

fn admit(shared: &Arc<Shared>, stream: TcpStream) {
    shared.stats.connections.fetch_add(1, Ordering::Relaxed);
    let peer = Peer(stream.peer());

    let (total, logging_in) =
        shared.sessions.with(|v| (v.len(), v.iter().filter(|s| s.user.is_none()).count()));
    if total >= MAX_SESSIONS || logging_in >= MAX_LOGGING_IN {
        shared.stats.refused.fetch_add(1, Ordering::Relaxed);
        kcore::flog!(NET, "sshd: {} refused: {} sessions, {} of them logging in", peer, total, logging_in);
        /* Reset, not closed: closing first on everyone turned away would
           keep a TCP slot a minute each, and run the kernel out of them */
        stream.abort();
        return;
    }

    let id = shared.next_id.fetch_add(1, Ordering::Relaxed);
    shared.sessions.with(|v| {
        v.push(SessionInfo {
            id, peer, started: boot_time_ns(), user: None, task: None, task_id: 0, command_id: 0, done: false,
        })
    });

    let ctx = SessionCtx { shared: shared.clone(), stream, id };
    /* Keep a dedicated session near its TCP input. The listener and
       separate command tasks keep their own placement. */
    match kcore::task::spawn_near_with(&format!("sshd/{}", peer), ctx.stream.rx_cpu(), ctx, session_main) {
        Some(task) => {
            let task_id = task.id();
            /* The listener alone takes entries out, so the session's is
               still there, whether or not it has finished by now */
            shared.sessions.with(|v| {
                if let Some(s) = v.iter_mut().find(|s| s.id == id) {
                    s.task_id = task_id;
                    s.task = Some(task);
                }
            });
        }
        None => {
            shared.sessions.with(|v| v.retain(|s| s.id != id));
            kcore::klog!(0, "sshd: no task for a session from {}", peer);
        }
    }
}

struct SessionCtx {
    shared: Arc<Shared>,
    stream: TcpStream,
    id: u64,
}

fn session_main(ctx: SessionCtx) {
    let SessionCtx { shared, stream, id } = ctx;
    let peer = Peer(stream.peer());
    let started = boot_time_ns();

    let mut link = KernelLink { stream, shared: &shared };
    let mut shell = KernelShell { shared: &shared, id, peer, user: None };
    let result = ssh::serve(&mut link, &mut shell, &shared.host, &CONFIG);
    /* A session that got to a login closes the usual way, its client first:
       its FIN, which follows the session's end at once, waited for a moment
       -- a server woken the moment the end comes would otherwise close
       before the FIN arrives, and keep the TIME-WAIT itself, a TCP slot a
       minute. One that never got to a login -- a scanner, a login that timed
       out -- is reset */
    if shell.user.is_some() {
        link.wait_for_end(CLIENT_FIN_MS);
        drop(link);
    } else {
        link.stream.abort();
    }

    let secs = boot_time_ns().saturating_sub(started) / NS_PER_SEC;
    match (&shell.user, result) {
        (Some(user), Ok(())) => kcore::flog!(NET, "sshd: {} from {} logged out after {} s", user, peer, secs),
        (Some(user), Err(e)) => kcore::flog!(NET, "sshd: {} from {} gone after {} s: {}", user, peer, secs, e),
        (None, Ok(())) => {}
        (None, Err(e)) => {
            shared.stats.unauthenticated.fetch_add(1, Ordering::Relaxed);
            kcore::flog!(NET, "sshd: {} gone before a login: {}", peer, e);
        }
    }

    shared.sessions.with(|v| {
        if let Some(s) = v.iter_mut().find(|s| s.id == id) {
            s.done = true;
        }
    });
}

/// The connection, and what else ssh needs of the kernel.
struct KernelLink<'a> {
    stream: TcpStream,
    shared: &'a Shared,
}

impl KernelLink<'_> {
    /// Until the client's end of the stream, at most `ms`: what it sends
    /// meanwhile is not read.
    fn wait_for_end(&mut self, ms: u64) {
        let until = boot_time_ns() + ms * NS_PER_MS;
        let mut scratch = [0u8; 256];
        loop {
            let now = boot_time_ns();
            if now >= until || self.shared.stop.load(Ordering::Acquire) {
                return;
            }
            let wait = ((until - now) / NS_PER_MS).clamp(1, POLL_MS);
            match self.stream.recv(&mut scratch, wait) {
                /* Data after the end, or nothing yet: on to the FIN */
                n if n > 0 || n == RECV_TIMEOUT => {}
                /* Its FIN -- or the connection gone */
                _ => return,
            }
        }
    }
}

impl ssh::Link for KernelLink<'_> {
    fn recv(&mut self, buf: &mut [u8], timeout_ms: u64) -> ssh::Recv {
        /* 0 would be forever to the kernel */
        let n = self.stream.recv(buf, timeout_ms.max(1));
        if n > 0 {
            ssh::Recv::Data(n as usize)
        } else if n == RECV_TIMEOUT {
            ssh::Recv::Timeout
        } else {
            ssh::Recv::Closed
        }
    }

    fn send(&mut self, mut data: &[u8]) -> bool {
        /* A client that takes nothing -- a suspended ssh -- must not keep a
           stop waiting: room is waited for a poll at a time, and for
           SEND_STALL_NS in all */
        let mut progress = boot_time_ns();
        while !data.is_empty() {
            let n = self.stream.send(data, POLL_MS);
            if n < 0 {
                return false;
            }
            if n == 0 {
                if self.shared.stop.load(Ordering::Acquire)
                    || boot_time_ns().saturating_sub(progress) >= SEND_STALL_NS
                {
                    return false;
                }
                continue;
            }
            progress = boot_time_ns();
            data = &data[n as usize..];
        }
        true
    }

    fn now_ms(&self) -> u64 {
        boot_time_ns() / NS_PER_MS
    }

    fn stopping(&self) -> bool {
        self.shared.stop.load(Ordering::Acquire)
    }

    fn random(&mut self, buf: &mut [u8]) -> bool {
        kcore::random::fill_random(buf)
    }

    /* A session that copies files -- SFTP's -- is given bulk buffers both
       ways, up to 512 KiB each, where it had the slot's 8 KiB, which a round
       trip of a WAN's holds a copy to a fraction of a MB/s by. They come
       from the kernel's 32, which a relay's connections and the cluster's
       links draw on too: a shell's session, which is typed at, keeps the
       slot's own, and with none to be had a copy goes on on them. */
    fn bulk(&mut self) {
        if !self.stream.grow() {
            kcore::klog!(1, "sshd: {}: no bulk buffers to be had, its copy stays on 8 KiB each way",
                         Peer(self.stream.peer()));
        }
    }
}

/// Who may log in -- the keys in the authorized list, whatever the user
/// name, there being one user -- and the kernel's shell behind the login.
struct KernelShell<'a> {
    shared: &'a Shared,
    id: u64,
    peer: Peer,
    user: Option<String>,
}

impl ssh::Shell for KernelShell<'_> {
    fn authorized(&mut self, _user: &str, key: &PublicKey) -> bool {
        self.shared.keys.with(|keys| keys.iter().any(|k| k.key == *key))
    }

    fn logged_in(&mut self, user: &str, key: &PublicKey) {
        self.user = Some(user.to_string());
        let name = user.to_string();
        let id = self.id;
        self.shared.sessions.with(|v| {
            if let Some(s) = v.iter_mut().find(|s| s.id == id) {
                s.user = Some(name);
            }
        });
        self.shared.stats.logins.fetch_add(1, Ordering::Relaxed);

        let comment = self
            .shared
            .keys
            .with(|keys| keys.iter().find(|k| k.key == *key).map(|k| k.comment.clone()))
            .unwrap_or_default();
        kcore::flog!(NET, "sshd: {} logged in from {} with {} {}", user, self.peer, key.fingerprint(), comment);
    }

    fn run(&mut self, line: &str, io: &mut dyn ssh::Io) {
        /* On a task of its own, with the session tended meanwhile; with no
           memory or task for that, here, as it always ran -- and a client
           that asks whether the server is there while it runs is not
           answered until it returns. */
        if deploy::handle(self.shared, line, io) {
            return;
        }
        if !run_beside(self.shared, self.id, line, io) {
            kcore::cmd::dispatch_session(line, &mut SessionIo(io));
        }
    }

    fn subsystem(&mut self, name: &str) -> Option<Box<dyn ssh::Subsystem>> {
        if name != SFTP {
            return None;
        }
        let user = self.user.clone().unwrap_or_default();
        Some(Box::new(SftpSession { server: sftp::Server::new(KernelFiles), user, peer: self.peer }))
    }
}

/* ------------------------------------------------------------------ */
/* SFTP: the files a client copies in and out                          */
/* ------------------------------------------------------------------ */

/// The one subsystem served.
const SFTP: &str = "sftp";

/// A session's SFTP server, run on the session's task -- what it did said
/// in the log as the session ends.
struct SftpSession {
    server: sftp::Server<KernelFiles>,
    user: String,
    peer: Peer,
}

impl ssh::Subsystem for SftpSession {
    fn input(&mut self, input: &[u8], out: &mut Vec<u8>) -> Result<usize, &'static str> {
        self.server.input(input, out)
    }

    fn window(&self) -> (u32, u32) {
        (sftp::WINDOW, sftp::WINDOW_LEAST)
    }
}

impl Drop for SftpSession {
    fn drop(&mut self) {
        let s = self.server.stats();
        kcore::flog!(
            NET,
            "sshd: {} from {}: sftp, {} files opened ({} to be written), {} bytes read and {} written, {} of {} requests refused",
            self.user, self.peer, s.opened, s.opened_to_write, s.read, s.written, s.refused, s.requests
        );
    }
}

/// The kernel's files, as an SFTP client names them: through `kcore::fs`,
/// every path exactly the one named.
struct KernelFiles;

fn file_error(e: Error) -> sftp::Error {
    match e {
        Error::NotFound => sftp::Error::NotFound,
        Error::NoMemory => sftp::Error::NoMemory,
        _ => sftp::Error::Failed,
    }
}

fn file_kind(kind: kcore::fs::Kind) -> sftp::Kind {
    match kind {
        kcore::fs::Kind::File => sftp::Kind::File,
        kcore::fs::Kind::Dir => sftp::Kind::Dir,
    }
}

impl sftp::Files for KernelFiles {
    type File = kcore::fs::File;
    const NAME_MAX: usize = kcore::fs::FILE_NAME_MAX;
    const PATH_MAX: usize = kcore::fs::FILE_PATH_MAX;

    fn stat(&mut self, path: &str) -> Result<sftp::Stat, sftp::Error> {
        let st = kcore::fs::stat(path).map_err(file_error)?;
        Ok(sftp::Stat { kind: file_kind(st.kind), size: st.size })
    }

    fn open(&mut self, path: &str, how: sftp::Open) -> Result<kcore::fs::File, sftp::Error> {
        let how = kcore::fs::Open { write: how.write, create: how.create, truncate: how.truncate, exclusive: how.exclusive };
        kcore::fs::File::open_with(path, how).map_err(file_error)
    }

    fn read(&mut self, file: &kcore::fs::File, offset: u64, buf: &mut [u8]) -> Result<usize, sftp::Error> {
        file.read_at(offset, buf).map_err(file_error)
    }

    fn write(&mut self, file: &kcore::fs::File, offset: u64, data: &[u8]) -> Result<(), sftp::Error> {
        file.write_growing(offset, data).map_err(file_error)
    }

    fn size(&mut self, file: &kcore::fs::File) -> Result<u64, sftp::Error> {
        file.size().map_err(file_error)
    }

    fn set_len(&mut self, file: &kcore::fs::File, size: u64) -> Result<(), sftp::Error> {
        file.set_len(size).map_err(file_error)
    }

    fn sync(&mut self, file: &kcore::fs::File) -> Result<(), sftp::Error> {
        file.sync().map_err(file_error)
    }

    fn entry(&mut self, dir: &str, index: usize) -> Result<Option<sftp::Entry>, sftp::Error> {
        let entry = kcore::fs::dir_entry(dir, index).map_err(file_error)?;
        Ok(entry.map(|e| sftp::Entry {
            name: e.name,
            kind: if e.dir { sftp::Kind::Dir } else { sftp::Kind::File },
            size: e.size,
        }))
    }

    fn make_dir(&mut self, path: &str) -> Result<(), sftp::Error> {
        kcore::fs::make_dir(path).map_err(file_error)
    }

    fn remove_file(&mut self, path: &str) -> Result<(), sftp::Error> {
        kcore::fs::remove_file(path).map_err(file_error)
    }

    fn remove_dir(&mut self, path: &str) -> Result<(), sftp::Error> {
        kcore::fs::remove_dir(path).map_err(file_error)
    }

    fn rename(&mut self, from: &str, to: &str) -> Result<(), sftp::Error> {
        kcore::fs::rename(from, to).map_err(file_error)
    }

    fn space(&mut self, path: &str) -> Result<sftp::Space, sftp::Error> {
        let space = kcore::fs::space(path).map_err(file_error)?;
        Ok(sftp::Space { total: space.total_bytes, free: space.free_bytes })
    }
}

/* ------------------------------------------------------------------ */
/* A command, on a task of its own                                     */
/* ------------------------------------------------------------------ */

/* A command runs for as long as it takes -- `hv wait` a minute, `top` its
   window -- and a session that runs it in its own task hears nothing from the
   client until it returns: not a window opening, not a keepalive. The client
   asks those (`ServerAliveInterval`) and hangs up on a server that does not
   answer; so the command runs on a task of its own, and the session tends
   the connection between moving its output out and the client's typing in. */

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
struct Pipe {
    state: Mutex<PipeState>,
    /// Output, the command asking for typing, the command done.
    to_session: Event,
    /// Room for output, typing, the session over.
    to_command: Event,
}

struct PipeState {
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
    /// The client's terminal, as the session last heard: what the command is
    /// told when it asks (`Output::terminal`).
    term: Option<ssh::Terminal>,
}

impl Pipe {
    fn new() -> Option<Pipe> {
        let mut out = VecDeque::new();
        out.try_reserve_exact(OUT_ROOM).ok()?;
        let mut typed = VecDeque::new();
        typed.try_reserve_exact(TYPED_ROOM).ok()?;
        Some(Pipe {
            state: Mutex::new(PipeState {
                out, typed, wants: false, closed: false, gone: false, go: false, done: false, term: None,
            })?,
            to_session: Event::new()?,
            to_command: Event::new()?,
        })
    }
}

/// The command's side of the pipe, as the kernel's shell calls it.
struct CommandSide(Arc<Pipe>);

impl kcore::cmd::Session for CommandSide {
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

    fn terminal(&mut self) -> Option<kcore::cmd::Terminal> {
        let term = self.0.state.lock().term;
        term.map(|t| kcore::cmd::Terminal { cols: t.cols, rows: t.rows, changes: t.changes })
    }
}

/// What the command's task is started with.
struct Job {
    line: String,
    pipe: Arc<Pipe>,
}

fn command_main(job: Job) {
    while !job.pipe.state.lock().go {
        job.pipe.to_command.wait_for(Duration::from_millis(TEND_MS));
    }
    kcore::cmd::dispatch_session(&job.line, &mut CommandSide(job.pipe.clone()));
    job.pipe.state.lock().done = true;
    job.pipe.to_session.signal();
}

/// Runs `line` on a task of its own and tends the session `id` while it
/// does: its output out as it comes, the client's typing in when it asks for
/// it, and the connection answered in between. Returns once the command has.
/// False, with nothing run, when there was no memory or no task for it.
fn run_beside(shared: &Shared, id: u64, line: &str, io: &mut dyn ssh::Io) -> bool {
    let Some(pipe) = Pipe::new() else { return false };
    let pipe = Arc::new(pipe);
    let mut command = String::new();
    if command.try_reserve_exact(line.len()).is_err() {
        return false;
    }
    command.push_str(line);
    let Some(task) = kcore::task::spawn_with("sshd/cmd", Job { line: command, pipe: pipe.clone() }, command_main)
    else {
        return false;
    };
    /* Its task the session's before it runs anything */
    let set_command = |task_id: usize| {
        shared.sessions.with(|v| {
            if let Some(s) = v.iter_mut().find(|s| s.id == id) {
                s.command_id = task_id;
            }
        })
    };
    set_command(task.id());
    {
        let mut st = pipe.state.lock();
        st.term = io.terminal();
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
        if wants && room > 0 {
            let room = core::cmp::min(room, typed.len());
            let got = io.read(&mut typed[..room], TEND_MS);
            /* A window-change taken in with the typing is the command's to
               know at once */
            let term = io.terminal();
            match got {
                Some(0) => pipe.state.lock().term = term,
                Some(k) => {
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
            pipe.state.lock().term = io.terminal();
        }
    }
    /* Its task has returned, or is about to: the handle waits for it */
    drop(task);
    set_command(0);
    true
}

/* The session's side of a command it runs, as the kernel asks for it: the
   output, and what the client types for a command that reads it
   (`hv attach`). The kernel counts in nanoseconds, the protocol crate in
   milliseconds -- rounded up, so a short wait is not turned into none. */
struct SessionIo<'x>(&'x mut dyn ssh::Io);

impl kcore::cmd::Session for SessionIo<'_> {
    fn write(&mut self, bytes: &[u8]) {
        self.0.write(bytes);
    }

    fn read(&mut self, buf: &mut [u8], timeout_ns: u64) -> Option<usize> {
        self.0.read(buf, timeout_ns.div_ceil(kcore::consts::NS_PER_MS))
    }

    fn terminal(&mut self) -> Option<kcore::cmd::Terminal> {
        self.0.terminal().map(|t| kcore::cmd::Terminal { cols: t.cols, rows: t.rows, changes: t.changes })
    }
}

/* An IPv4 address in host byte order, dotted */
struct Ip(u32);

impl fmt::Display for Ip {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let b = self.0.to_be_bytes();
        write!(f, "{}.{}.{}.{}", b[0], b[1], b[2], b[3])
    }
}

/* The other end of a connection: address and port */
#[derive(Clone, Copy)]
struct Peer((u32, u16));

impl fmt::Display for Peer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}", Ip(self.0 .0), self.0 .1)
    }
}
