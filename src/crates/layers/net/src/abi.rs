//! The layer's single instances, one DHCP client per device, and the few
//! names it is called by from outside Rust.
//!
//! There used to be fifty more of those names here: one per call a C++ view
//! of the layer made. The views are gone and so are they. What is left is
//! what C++ genuinely still calls -- the tracer and the panic path into
//! netconsole, boot into TCP -- and the TCP calls and the HTTP download a
//! loadable module binds by name, which have to be a C ABI because a module
//! is linked on its own.

use alloc::boxed::Box;
use crate::device::{Device, DEVICES, MAX_DEVICES};
use crate::nic::Nic;
use kcore::once::OnceBox;
use kcore::klog;
use kcore::trace::{self, TcpOpen, TcpOpenWhat};

use crate::arp::ArpTable;
use crate::dhcp::Dhcp;
use crate::dns::Dns;
use crate::icmp::Icmp;
use crate::nat::Nat;
use crate::netconsole::NETCONSOLE;
use crate::udp_shell::UdpShell;

static ARP: OnceBox<ArpTable> = OnceBox::new();
static ICMP: OnceBox<Icmp> = OnceBox::new();
static DNS: OnceBox<Dns> = OnceBox::new();
static DHCP: [OnceBox<Dhcp>; MAX_DEVICES] = [const { OnceBox::new() }; MAX_DEVICES];
static NAT: OnceBox<Nat> = OnceBox::new();
static UDP_SHELL: OnceBox<UdpShell> = OnceBox::new();

pub(crate) fn arp_table() -> Option<&'static ArpTable> {
    match ARP.get_or_try_init(|| ArpTable::new().map(Box::new)) {
        Some(arp) => Some(arp),
        None => {
            klog!(0, "arp: no memory for the table");
            None
        }
    }
}

/// A lookup from under a connection lock must never create the table.
pub(crate) fn arp_if_made() -> Option<&'static ArpTable> {
    ARP.get()
}

pub(crate) fn icmp() -> Option<&'static Icmp> {
    match ICMP.get_or_try_init(|| Icmp::new().map(Box::new)) {
        Some(icmp) => Some(icmp),
        None => {
            klog!(0, "icmp: no memory");
            None
        }
    }
}

pub(crate) fn dns() -> Option<&'static Dns> {
    match DNS.get_or_try_init(|| Dns::new().map(Box::new)) {
        Some(dns) => Some(dns),
        None => {
            klog!(0, "dns: no memory for the resolver");
            None
        }
    }
}

pub(crate) fn dhcp(dev: &'static Device) -> Option<&'static Dhcp> {
    match DHCP[dev.slot()].get_or_try_init(|| Dhcp::new().map(Box::new)) {
        Some(dhcp) => Some(dhcp),
        None => {
            klog!(0, "dhcp: no memory for a client");
            None
        }
    }
}

/// The resolver and a device's DHCP client if anything has made them yet:
/// for a question that must not be what makes them -- one asked from where
/// nothing may allocate.
pub(crate) fn dns_if_made() -> Option<&'static Dns> {
    DNS.get()
}

pub(crate) fn dhcp_if_made(dev: &'static Device) -> Option<&'static Dhcp> {
    DHCP[dev.slot()].get()
}

pub(crate) fn dhcp_stop_all() {
    for index in 0..DEVICES.count() {
        let Some(dev) = DEVICES.at(index) else { continue };
        if let Some(client) = dhcp_if_made(dev) {
            client.stop();
        }
    }
}

pub(crate) fn nat() -> Option<&'static Nat> {
    match NAT.get_or_try_init(|| Nat::new().map(Box::new)) {
        Some(nat) => Some(nat),
        None => {
            klog!(0, "nat: no memory");
            None
        }
    }
}

/* ---- the shell over UDP ---- */
fn udp_shell() -> Option<&'static UdpShell> {
    match UDP_SHELL.get_or_try_init(|| UdpShell::new().map(Box::new)) {
        Some(shell) => Some(shell),
        None => {
            klog!(0, "udpshell: no memory");
            None
        }
    }
}

/// The same, for the boot path in this crate.
pub(crate) fn udp_shell_start(nic: Nic, port: u16) -> bool {
    match udp_shell() {
        Some(shell) => shell.start(nic, port),
        None => false,
    }
}

pub(crate) fn udp_shell_stop() {
    if let Some(shell) = udp_shell() {
        shell.stop();
    }
}

/* ---- the kernel log over UDP ---- */

/// Arm capture from the kernel command line: 1 armed, 0 not asked for.
#[no_mangle]
pub extern "C" fn rust_netconsole_setup() -> i32 {
    if NETCONSOLE.setup() { 1 } else { 0 }
}

/// One message into the ring. Called for every line the tracer produces and
/// from the panic printer, so from any context.
///
/// # Safety
/// `s` points at `len` readable bytes.
#[no_mangle]
pub unsafe extern "C" fn rust_netconsole_log(s: *const u8, len: usize) {
    if s.is_null() || len == 0 {
        return;
    }

    NETCONSOLE.log(unsafe { core::slice::from_raw_parts(s, len) });
}

#[no_mangle]
pub extern "C" fn rust_netconsole_panic_mark() {
    NETCONSOLE.panic_mark();
}

#[no_mangle]
pub extern "C" fn rust_netconsole_panic_flush() {
    NETCONSOLE.panic_flush();
}

/* ---- TCP ---- */

use crate::tcp::{Conn, Receive, TCP};
use kcore::owner::Owner;
use kcore::sync::PreemptSpinLock;

/// What a module holds a connection as: a word of its slot and the slot's
/// generation (ffi's tcp.rs), 0 for none.
type ConnWord = usize;
const NO_CONN: ConnWord = 0;

/// The connection a word from outside names: one of the pool's, while it is
/// still the connection the word was made for, or none. The pool is an array
/// that lives as long as the kernel, so whatever the word, what it finds is
/// safe to look at in whatever state it is in.
fn conn_of(conn: ConnWord) -> Option<&'static Conn> {
    TCP.by_word(conn)
}

/// Whose each word handed out is -- the module whose code asked for it --
/// a slot of the pool's each: what the loader's take-down closes a module's
/// connections and listeners by (`close_owned_by`), where a listener a
/// module left kept its port, and a connection its slot, for the uptime. A
/// word kept here past its connection's end is stale by its generation, and
/// finds nothing.
static OWNED: [PreemptSpinLock<(ConnWord, Owner)>; crate::tcp::MAX_CONNECTIONS] =
    [const { PreemptSpinLock::new((NO_CONN, Owner::IMAGE)) }; crate::tcp::MAX_CONNECTIONS];

/// `conn`'s word, kept as `owner`'s.
fn handed(conn: &'static Conn, owner: Owner) -> ConnWord {
    let word = TCP.word_of(conn);
    if let Some(slot) = TCP.slot_index(conn).and_then(|i| OWNED.get(i)) {
        *slot.lock() = (word, owner);
    }
    word
}

/// Whose `word` is, while it is the word kept for its slot.
fn owner_of(word: ConnWord) -> Owner {
    let Some(slot) = conn_of(word).and_then(|c| TCP.slot_index(c)).and_then(|i| OWNED.get(i)) else {
        return Owner::IMAGE;
    };
    let kept = *slot.lock();
    if kept.0 == word { kept.1 } else { Owner::IMAGE }
}

/// `word` closed: kept as nobody's.
fn forget(word: ConnWord) {
    if let Some(slot) = conn_of(word).and_then(|c| TCP.slot_index(c)).and_then(|i| OWNED.get(i)) {
        let mut kept = slot.lock();
        if kept.0 == word {
            *kept = (NO_CONN, Owner::IMAGE);
        }
    }
}

/// The connections and listeners the module called `name` was handed and
/// never closed, closed -- as its own close would: how many.
pub(crate) fn close_owned_by(name: &[u8]) -> usize {
    let mut closed = 0;
    for slot in OWNED.iter() {
        let word = {
            let mut kept = slot.lock();
            if kept.0 == NO_CONN || !kept.1.is_module(name) {
                continue;
            }
            core::mem::replace(&mut *kept, (NO_CONN, Owner::IMAGE)).0
        };
        /* Off the slot's lock: a close takes the connection's */
        if let Some(conn) = conn_of(word) {
            TCP.close(conn);
            closed += 1;
        }
    }
    closed
}

/// Set the connection pool up and start its timer's task: 0 started, -1
/// not.
#[no_mangle]
pub extern "C" fn rust_tcp_init() -> i32 {
    if TCP.init() && TCP.start_timer() { 0 } else { -1 }
}

/* ---- TCP, as a module calls it ---- */

/* A module is linked on its own and binds these by name, which is why they
 * are a C ABI; nothing inside the kernel image comes through here -- the
 * HTTP client and, through the transport it is handed, the TLS client call
 * `TCP` itself. */

/// The bytes queued within `timeout_ms` (0: wait for room as long as it
/// takes): 0 when the time found room for none, -1 once the connection is
/// gone.
///
/// # Safety
/// `conn` came from a listen, accept or connect, and `buf` holds `len` bytes.
#[no_mangle]
pub unsafe extern "C" fn kernel_tcp_send_timeout(
    conn: ConnWord, buf: *const u8, len: usize, timeout_ms: u64,
) -> isize {
    let conn = match conn_of(conn) { Some(conn) => conn, None => return -1 };
    if buf.is_null() {
        return -1;
    }
    TCP.send(conn, unsafe { core::slice::from_raw_parts(buf, len) }, timeout_ms)
}

/// The byte count, 0 at EOF, -1 on error (including a reset), -2 on timeout.
///
/// # Safety
/// `conn` came from a listen, accept or connect, and `buf` takes `len` bytes.
#[no_mangle]
pub unsafe extern "C" fn kernel_tcp_recv(
    conn: ConnWord, buf: *mut u8, len: usize, timeout_ms: u64,
) -> isize {
    let conn = match conn_of(conn) { Some(conn) => conn, None => return -1 };
    if buf.is_null() {
        return -1;
    }
    TCP.recv(conn, unsafe { core::slice::from_raw_parts_mut(buf, len) }, timeout_ms)
}

/// What a listener's connections buffer, as the ABI says it
/// (`ffi::tcp::TCP_BUFFERS_*`): None for a word that is none of them.
fn buffers_of(buffers: u32) -> Option<crate::tcp::Buffers> {
    match buffers {
        ffi::tcp::TCP_BUFFERS_SMALL => Some(crate::tcp::Buffers::Small),
        ffi::tcp::TCP_BUFFERS_BULK => Some(crate::tcp::Buffers::Bulk),
        ffi::tcp::TCP_BUFFERS_GROWABLE => Some(crate::tcp::Buffers::Growable),
        _ => None,
    }
}

/// A server of Rust's -- sshd's -- owns its connections rather than borrowing
/// one: it listens on a device's port, accepts, and closes both what it
/// accepted and the listener. `dev` is a `kernel_net_find` handle; `backlog`
/// is how many connections nobody has accepted yet the listener holds at
/// most, taken into 1..=16 -- past them a SYN is dropped and its peer tries
/// again; `buffers`, what each connection it accepts buffers
/// (`tcp::Buffers`): the slot's own, bulk ones both ways -- a relay's -- or
/// the slot's own, grown later (`kernel_tcp_grow`) -- a login server's.
#[no_mangle]
pub extern "C" fn kernel_tcp_listen(owner: usize, dev: usize, port: u16, backlog: usize, buffers: u32) -> ConnWord {
    if dev == 0 || port == 0 {
        return NO_CONN;
    }
    let nic = match Nic::from_handle(dev) {
        Some(nic) => nic,
        None => return NO_CONN,
    };
    let Some(buffers) = buffers_of(buffers) else { return NO_CONN };
    match TCP.listen_with(&nic, port, backlog, buffers) {
        Some(conn) => handed(conn, Owner::at(owner)),
        None => NO_CONN,
    }
}

/// The networks at `nets` (`count` of them), for an allowlist: None for a
/// null pointer with some, or more than a list holds.
///
/// # Safety
/// `nets` points at `count` readable `TcpNet`s when `count` is past 0.
unsafe fn nets_of(nets: *const ffi::tcp::TcpNet, count: usize) -> Option<([(u32, u8); crate::tcp::ALLOW_MAX], usize)> {
    if count > crate::tcp::ALLOW_MAX || (count > 0 && nets.is_null()) {
        return None;
    }
    let mut out = [(0u32, 0u8); crate::tcp::ALLOW_MAX];
    if count > 0 {
        // SAFETY: the caller's `count` TcpNets at `nets`.
        let given = unsafe { core::slice::from_raw_parts(nets, count) };
        for (o, n) in out.iter_mut().zip(given) {
            *o = (n.ip, n.prefix);
        }
    }
    Some((out, count))
}

/// `kernel_tcp_listen`, answering `nets` alone (`Tcp::listen_allowed`).
///
/// # Safety
/// `nets` points at `count` readable `TcpNet`s when `count` is past 0.
#[no_mangle]
pub unsafe extern "C" fn kernel_tcp_listen_allowed(owner: usize, dev: usize, port: u16, backlog: usize, buffers: u32,
                                                   nets: *const ffi::tcp::TcpNet, count: usize) -> ConnWord {
    if dev == 0 || port == 0 {
        return NO_CONN;
    }
    let Some(nic) = Nic::from_handle(dev) else { return NO_CONN };
    // SAFETY: the caller's contract, passed on.
    let Some((list, n)) = (unsafe { nets_of(nets, count) }) else { return NO_CONN };
    let Some(buffers) = buffers_of(buffers) else { return NO_CONN };
    match TCP.listen_allowed(&nic, port, backlog, buffers, &list[..n]) {
        Some(conn) => handed(conn, Owner::at(owner)),
        None => NO_CONN,
    }
}

/// A listener's allowlist changed (`Tcp::set_allowed`).
///
/// # Safety
/// `nets` points at `count` readable `TcpNet`s when `count` is past 0.
#[no_mangle]
pub unsafe extern "C" fn kernel_tcp_set_allowed(listener: ConnWord, nets: *const ffi::tcp::TcpNet, count: usize,
                                                any: bool) -> i32 {
    let Some(conn) = conn_of(listener) else { return -1 };
    let done = if any {
        TCP.set_allowed(conn, None)
    } else {
        // SAFETY: the caller's contract, passed on.
        let Some((list, n)) = (unsafe { nets_of(nets, count) }) else { return -1 };
        TCP.set_allowed(conn, Some(&list[..n]))
    };
    if done { 0 } else { -1 }
}

/// A task waiting in a receive on `conn` woken, as by a timeout, if the
/// connection is still the one of `generation` (`Tcp::wake`).
#[no_mangle]
pub extern "C" fn kernel_tcp_wake(conn: ConnWord, generation: u64) {
    if let Some(conn) = conn_of(conn) {
        TCP.wake(conn, generation);
    }
}

/// What a wake of `conn` is held to (`Tcp::generation`): 0 for no
/// connection.
#[no_mangle]
pub extern "C" fn kernel_tcp_generation(conn: ConnWord) -> u64 {
    conn_of(conn).map_or(0, |c| TCP.generation(c))
}

/// A connection's own floor for its timeout (`Tcp::set_rto_floor`).
#[no_mangle]
pub extern "C" fn kernel_tcp_set_rto_floor(conn: ConnWord, ms: u32) -> i32 {
    let Some(conn) = conn_of(conn) else { return -1 };
    if TCP.set_rto_floor(conn, u64::from(ms)) { 0 } else { -1 }
}

/// The connection given bulk buffers both ways, under way (`Tcp::grow`): 0
/// when it has one either way it did not have, -1 when not -- a word that
/// is no connection's among the reasons.
#[no_mangle]
pub extern "C" fn kernel_tcp_grow(conn: ConnWord) -> i32 {
    let Some(conn) = conn_of(conn) else { return -1 };
    if TCP.grow(conn) { 0 } else { -1 }
}

/// Logical CPU of an accepted RX group, or the sentinel for no sample.
#[no_mangle]
pub extern "C" fn kernel_tcp_rx_cpu(conn: ConnWord) -> u32 {
    TCP.rx_cpu(conn).unwrap_or(u32::MAX)
}

/// An active open, for a module: to `ip`:`port` (host byte order) through the
/// device `dev` names -- a `kernel_net_find` handle -- from an ephemeral port.
/// Blocks until the connection is up or the connect timeout has passed: null
/// then, and for a handle that names no device.
#[no_mangle]
pub extern "C" fn kernel_tcp_connect(owner: usize, dev: usize, ip: u32, port: u16) -> ConnWord {
    if dev == 0 || port == 0 {
        return NO_CONN;
    }
    let nic = match Nic::from_handle(dev) {
        Some(nic) => nic,
        None => {
            if trace::on::<TcpOpen>() {
                trace::emit(&TcpOpen {
                    ip, rport: port, slot: u8::MAX, what: TcpOpenWhat::NicError as u8, ..Default::default()
                });
            }
            return NO_CONN;
        }
    };
    /* The slot's own buffer: what a module opens -- hv's forwards among
     * them -- someone outside may have it open, and a bulk buffer each
     * would be heap for the asking. */
    match TCP.connect(&nic, ip, port, 0, Receive::Small) {
        Some(conn) => handed(conn, Owner::at(owner)),
        None => NO_CONN,
    }
}

/// `kernel_tcp_connect`, with bulk buffers both ways (`Receive::Both`): for a
/// module whose connection carries as much as it takes in -- the cluster's
/// link between hosts. Each buffer the slot's own when the heap has none.
#[no_mangle]
pub extern "C" fn kernel_tcp_connect_bulk(owner: usize, dev: usize, ip: u32, port: u16) -> ConnWord {
    if dev == 0 || port == 0 {
        return NO_CONN;
    }
    let nic = match Nic::from_handle(dev) {
        Some(nic) => nic,
        None => {
            if trace::on::<TcpOpen>() {
                trace::emit(&TcpOpen {
                    ip, rport: port, slot: u8::MAX, what: TcpOpenWhat::NicError as u8, ..Default::default()
                });
            }
            return NO_CONN;
        }
    };
    match TCP.connect(&nic, ip, port, 0, Receive::Both) {
        Some(conn) => handed(conn, Owner::at(owner)),
        None => NO_CONN,
    }
}

/// A download, for a module: what `url` answers with, by HTTP or HTTPS, in a
/// new file at `path`, through the image's own client -- TLS, and the bulk
/// receive window `kernel_tcp_connect` does not give -- `progress` called
/// with `ctx` as the body comes, and stopping it when it answers false
/// (`wget::fetch`). The body's length, or an `HTTP_FETCH_` code.
///
/// # Safety
/// `url` and `path` point at `url_len` and `path_len` bytes, and `progress`
/// may be called with `ctx` until this returns.
#[no_mangle]
pub unsafe extern "C" fn kernel_http_fetch(
    url: *const u8, url_len: usize, path: *const u8, path_len: usize, progress: ffi::http::HttpProgress,
    ctx: *mut core::ffi::c_void,
) -> i64 {
    use ffi::http::*;
    use crate::wget::Fetch;

    if url.is_null() || path.is_null() {
        return HTTP_FETCH_URL;
    }
    let url = unsafe { core::slice::from_raw_parts(url, url_len) };
    let path = unsafe { core::slice::from_raw_parts(path, path_len) };
    let (Ok(url), Ok(path)) = (core::str::from_utf8(url), core::str::from_utf8(path)) else {
        return HTTP_FETCH_URL;
    };
    /* The caller's to be called with its `ctx` until this returns */
    let mut watch = |done: u64, total: u64| unsafe { progress(ctx, done, total) };
    match crate::wget::fetch(url, path, &mut watch) {
        Ok(len) => i64::try_from(len).unwrap_or(i64::MAX),
        Err(Fetch::Url) => HTTP_FETCH_URL,
        Err(Fetch::Resolve) => HTTP_FETCH_RESOLVE,
        Err(Fetch::Connect) => HTTP_FETCH_CONNECT,
        Err(Fetch::Tls) => HTTP_FETCH_TLS,
        Err(Fetch::Answer) => HTTP_FETCH_ANSWER,
        Err(Fetch::Redirects) => HTTP_FETCH_REDIRECTS,
        Err(Fetch::NoMemory) => HTTP_FETCH_NO_MEMORY,
        Err(Fetch::NoDevice) => HTTP_FETCH_NO_DEVICE,
        Err(Fetch::Exists) => HTTP_FETCH_EXISTS,
        Err(Fetch::Create) => HTTP_FETCH_CREATE,
        Err(Fetch::Write) => HTTP_FETCH_WRITE,
        Err(Fetch::Cut) => HTTP_FETCH_CUT,
        Err(Fetch::Cancelled) => HTTP_FETCH_CANCELLED,
        Err(Fetch::Status(status)) => HTTP_FETCH_STATUS - i64::from(status),
    }
}

/// The next connection on the listener's port: null once `timeout_ms` passes
/// with none, or once the listener is closed -- or for a `listener` that is
/// not a connection at all.
#[no_mangle]
pub extern "C" fn kernel_tcp_accept(
    listener: ConnWord, timeout_ms: u64,
) -> ConnWord {
    /* The connection is whoever's the listener is */
    let owner = owner_of(listener);
    let listener = match conn_of(listener) {
        Some(listener) => listener,
        None => return NO_CONN,
    };
    match TCP.accept(listener, timeout_ms) {
        Some(conn) => handed(conn, owner),
        None => NO_CONN,
    }
}

/// Closes what a listen, accept or connect gave out. The caller does not use
/// it again: the slot is another connection's before long.
#[no_mangle]
pub extern "C" fn kernel_tcp_close(conn: ConnWord) {
    forget(conn);
    if let Some(conn) = conn_of(conn) {
        TCP.close(conn);
    }
}

/// A connection a server refuses or drops: reset, so that its slot does not
/// sit out TIME-WAIT. As with `kernel_tcp_close`, not used again.
#[no_mangle]
pub extern "C" fn kernel_tcp_abort(conn: ConnWord) {
    forget(conn);
    if let Some(conn) = conn_of(conn) {
        TCP.abort(conn);
    }
}

/// Who is at the other end: the address in host byte order, and the port.
///
/// # Safety
/// `ip` and `port` are writable or null.
#[no_mangle]
pub unsafe extern "C" fn kernel_tcp_peer(
    conn: ConnWord, ip: *mut u32, port: *mut u16,
) {
    let conn = match conn_of(conn) { Some(conn) => conn, None => return };
    let (addr, remote) = TCP.peer(conn);
    unsafe {
        if let Some(ip) = ip.as_mut() {
            *ip = addr;
        }
        if let Some(port) = port.as_mut() {
            *port = remote;
        }
    }
}
