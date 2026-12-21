use super::{rate, send_all, BenchWrite, ALPN, CHUNK, DEFAULT_MB, MAX_MB, MB, WAIT_MS};
use alloc::string::String;
use alloc::sync::Arc;
use kcore::{cpu, task, sync::TryLock};
use alloc::vec;
use core::fmt::Write;
use kcore::cmd::Output;
use kcore::net::Nic;
use kcore::tcp::{TcpListener, TcpStream, RECV_TIMEOUT};
use kcore::time::boot_time_ns;
use tls::pinned::{Client, ClientStream, Fingerprint, Flush, Read, Recv, Server, ServerStream, Socket, HANDSHAKE_MS};
use zeroize::Zeroizing;

const USAGE: &str = "tlsbench [mb=16] [raw [oneway [pattern] [streams=N] [start_ms=N]]] listen|connect=IP [id=/etc/ipc/tls/identity.pem] \
                     [peer=64hex] [nic=eth3] [port=39241] [rto=20] [cpu=auto|any|caller|N]";
const LONG_MB: u64 = 128 * 1024;
const STEP: u64 = 256 * MB;
const DEFAULT_IDENTITY: &str = "/etc/ipc/tls/identity.pem";
const DEFAULT_PORT: u16 = 39241;
const DEFAULT_RTO_MS: u32 = 20;
const PEM_MAX: usize = 16 * 1024;

struct Sock(TcpStream);

impl Socket for Sock {
    fn recv(&mut self, buf: &mut [u8], wait_ms: u64) -> Recv {
        match self.0.recv(buf, wait_ms) {
            n if n > 0 => Recv::Data(n as usize),
            0 => Recv::End,
            RECV_TIMEOUT => Recv::Idle,
            _ => Recv::Failed,
        }
    }

    fn send(&mut self, buf: &[u8], wait_ms: u64) -> Option<usize> {
        let n = self.0.send(buf, wait_ms);
        (n >= 0).then_some(n as usize)
    }
}

struct RawStream {
    tcp: TcpStream,
    failed: bool,
}

enum NetStream {
    Raw(RawStream),
    Client(ClientStream<Sock>),
    Server(ServerStream<Sock>),
}

impl NetStream {
    fn raw(tcp: TcpStream) -> Self {
        Self::Raw(RawStream { tcp, failed: false })
    }

    fn read(&mut self, buf: &mut [u8]) -> Read {
        match self {
            Self::Raw(s) => match s.tcp.recv(buf, WAIT_MS) {
                n if n > 0 => Read::Data(n as usize),
                0 => Read::End,
                RECV_TIMEOUT => Read::Idle,
                _ => Read::Failed,
            },
            Self::Client(s) => s.read(buf, WAIT_MS),
            Self::Server(s) => s.read(buf, WAIT_MS),
        }
    }

    fn tcp(&self) -> &TcpStream {
        match self {
            Self::Raw(s) => &s.tcp,
            Self::Client(s) => &s.socket().0,
            Self::Server(s) => &s.socket().0,
        }
    }

    fn close(self) {
        match self {
            Self::Raw(_) => {}
            Self::Client(s) => {
                let _ = s.close(WAIT_MS);
            }
            Self::Server(s) => {
                let _ = s.close(WAIT_MS);
            }
        }
    }
}

impl BenchWrite for NetStream {
    fn write_chunk(&mut self, mut data: &[u8], max_pending: usize) -> bool {
        match self {
            Self::Raw(s) => {
                while !data.is_empty() {
                    match s.tcp.send(data, WAIT_MS) {
                        n if n > 0 => data = &data[n as usize..],
                        _ => {
                            s.failed = true;
                            return false;
                        }
                    }
                }
                true
            }
            Self::Client(s) => s.write(data, max_pending),
            Self::Server(s) => s.write(data, max_pending),
        }
    }

    fn flush_chunk(&mut self, wait_ms: u64) -> Flush {
        match self {
            Self::Raw(s) if s.failed => Flush::Failed,
            Self::Raw(_) => Flush::Done,
            Self::Client(s) => s.flush(wait_ms),
            Self::Server(s) => s.flush(wait_ms),
        }
    }
}

#[derive(Clone, Copy)]
enum Side {
    Listen,
    Connect(u32),
}

fn hex_digit(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn parse_fingerprint(text: &str) -> Option<Fingerprint> {
    if text.len() != 64 {
        return None;
    }
    let mut out = [0u8; 32];
    for (i, pair) in text.as_bytes().chunks_exact(2).enumerate() {
        out[i] = (hex_digit(pair[0])? << 4) | hex_digit(pair[1])?;
    }
    Some(out)
}

fn load_identity(path: &str) -> Result<web::x509::Identity, String> {
    let bytes = Zeroizing::new(kcore::fs::read(path, PEM_MAX).map_err(|_| alloc::format!("cannot read {}", path))?);
    let text = core::str::from_utf8(&bytes).map_err(|_| alloc::format!("{} is not text", path))?;
    let key = Zeroizing::new(web::x509::pem_decode("PRIVATE KEY", text)
        .ok_or_else(|| alloc::format!("{} has no PRIVATE KEY", path))?);
    let cert = web::x509::pem_decode("CERTIFICATE", text)
        .ok_or_else(|| alloc::format!("{} has no CERTIFICATE", path))?;
    Ok(web::x509::Identity { key, cert })
}

fn prepare(tcp: TcpStream, rto_ms: u32) -> Result<TcpStream, String> {
    tcp.set_rto_floor(rto_ms).map_err(|_| String::from("cannot set the link's RTO floor"))?;
    Ok(tcp)
}

fn server_session(id: &web::x509::Identity, peer: Fingerprint, tcp: TcpStream) -> Result<NetStream, String> {
    let server = Server::new(&id.cert, &id.key, &[peer], &[ALPN]).map_err(|e| alloc::format!("server: {:?}", e))?;
    match server.accept(Sock(tcp), HANDSHAKE_MS) {
        Ok(session) => Ok(NetStream::Server(session)),
        Err((sock, why)) => {
            sock.0.abort();
            Err(alloc::format!("the handshake refused: {}", why.name()))
        }
    }
}

fn client_session(id: &web::x509::Identity, peer: Fingerprint, tcp: TcpStream, ip: u32)
    -> Result<NetStream, String>
{
    let client = Client::new(&id.cert, &id.key, &[peer], &[ALPN]).map_err(|e| alloc::format!("client: {:?}", e))?;
    match client.connect(Sock(tcp), ip, HANDSHAKE_MS) {
        Ok(session) => Ok(NetStream::Client(session)),
        Err((sock, why)) => {
            sock.0.abort();
            Err(alloc::format!("the handshake refused: {}", why.name()))
        }
    }
}

// An offset-dependent payload catches swapped DMA ranges even if the
// device recalculates a valid checksum for the wrong bytes.
fn pattern_byte(offset: u64) -> u8 {
    let n = offset as u32;
    (n ^ (n >> 8) ^ (n >> 16) ^ (n >> 24) ^ 0xa5) as u8
}

fn send_pattern(stream: &mut NetStream, total: u64) -> bool {
    let mut buf = vec![0u8; CHUNK];
    let mut sent = 0;
    while sent < total {
        let n = CHUNK.min((total - sent) as usize);
        for (i, b) in buf[..n].iter_mut().enumerate() {
            *b = pattern_byte(sent + i as u64);
        }
        if !stream.write_chunk(&buf[..n], 1) { return false; }
        sent += n as u64;
    }
    true
}

// Timestamps stay in the worker until after the final confirmation.
struct Marks(alloc::vec::Vec<u64>);

impl Marks {
    fn new(total: u64) -> Result<Self, String> {
        let mut times = alloc::vec::Vec::new();
        if total > MAX_MB * MB {
            times.try_reserve_exact((total / STEP) as usize).map_err(|_| "no room for timestamps")?;
        }
        Ok(Self(times))
    }

    fn observe(&mut self, n: u64) {
        if self.0.capacity() != 0 && n / STEP > self.0.len() as u64 { self.0.push(boot_time_ns()); }
    }
}

fn receive_all(stream: &mut NetStream, total: u64, pattern: bool, marks: &mut Marks) -> Result<(), String> {
    let mut buf = vec![0u8; CHUNK];
    let mut got = 0u64;
    while got < total {
        match stream.read(&mut buf) {
            Read::Data(n) => {
                if n as u64 > total - got { return Err(String::from("extra bytes")); }
                if pattern {
                    for (i, &b) in buf[..n].iter().enumerate() {
                        let offset = got + i as u64;
                        if b != pattern_byte(offset) {
                            return Err(alloc::format!("wrong byte at offset {offset}"));
                        }
                    }
                    got += n as u64;
                    continue;
                }
                const WORD: u64 = 0x5A5A_5A5A_5A5A_5A5A;
                let mut words = buf[..n].chunks_exact(8);
                let bad = words.by_ref().any(|word| u64::from_ne_bytes(word.try_into().unwrap()) != WORD)
                    || words.remainder().iter().any(|&b| b != 0x5A);
                if bad {
                    return Err(String::from("the received bytes differ"));
                }
                got += n as u64;
                marks.observe(got);
            }
            other => return Err(alloc::format!("reading ended {:?} at {} of {} bytes", other, got, total)),
        }
    }
    Ok(())
}

#[derive(Clone, Copy)]
enum Placement {
    Auto,
    Any,
    Caller,
    On(usize),
}

struct Transfer {
    side: Side,
    tcp: TcpStream,
    total: u64,
    oneway: bool,
    pattern: bool,
    start_ms: Option<u64>,
    tls: Option<(web::x509::Identity, Fingerprint)>,
}

struct Sample {
    marks: Marks,
    rx_start: u64,
    rx_done: u64,
    tx_start: u64,
    tx_done: u64,
    app_cpu: u32,
    app_end: u32,
    rx_end: Option<u32>,
}

fn transfer(job: Transfer) -> Result<Sample, String> {
    let Transfer { side, tcp, total, oneway, pattern, start_ms, tls } = job;
    // Independent clients can name the same local uptime. Always
    // report actual timestamps so the caller can check start skew.
    if let Some(target) = start_ms {
        let delay = target.saturating_sub(boot_time_ns() / 1_000_000);
        if delay != 0 { task::sleep_ms(delay); }
    }
    let app_cpu = cpu::id();
    let mut stream = match (side, tls) {
        (_, None) => NetStream::raw(tcp),
        (Side::Listen, Some((id, peer))) => server_session(&id, peer, tcp)?,
        (Side::Connect(ip), Some((id, peer))) => client_session(&id, peer, tcp, ip)?,
    };
    let mut marks = Marks::new(total)?;
    let (rx_start, rx_done, tx_start, tx_done);
    if matches!(side, Side::Listen) {
        rx_start = boot_time_ns();
        receive_all(&mut stream, total, pattern, &mut marks)?;
        rx_done = boot_time_ns();
        tx_start = boot_time_ns();
        if oneway {
            // Confirm only after the last byte was checked. This lets
            // the initiator time all connections against a single clock.
            if !stream.write_chunk(b"K", 1) {
                return Err(String::from("cannot confirm the transfer"));
            }
        } else if !send_all(&mut stream, total) {
            return Err(String::from("the server's sending failed"));
        }
        tx_done = boot_time_ns();
    } else {
        tx_start = boot_time_ns();
        let sent = if pattern { send_pattern(&mut stream, total) }
            else if oneway && total > MAX_MB * MB { super::send_observed(&mut stream, total, |n| marks.observe(n)) }
            else { send_all(&mut stream, total) };
        if !sent {
            return Err(String::from("the client's sending failed"));
        }
        tx_done = boot_time_ns();
        rx_start = boot_time_ns();
        if oneway {
            let mut ack = [0];
            if !matches!(stream.read(&mut ack), Read::Data(1)) || ack != *b"K" {
                return Err(String::from("missing transfer confirmation"));
            }
        } else {
            receive_all(&mut stream, total, pattern, &mut marks)?;
        }
        rx_done = boot_time_ns();
    }
    let app_end = cpu::id();
    let rx_end = stream.tcp().rx_cpu();
    stream.close();
    Ok(Sample { marks, rx_start, rx_done, tx_start, tx_done, app_cpu, app_end, rx_end })
}

// Keep the command output on its caller. The worker owns both the
// connection and the transfer buffers, and joins before module return.
type Reply = Arc<TryLock<Option<Result<Sample, String>>>>;

fn worker((job, reply): (Transfer, Reply)) {
    let result = transfer(job);
    *reply.try_lock().expect("single writer before join") = Some(result);
}

struct Running {
    task: task::TaskHandle,
    reply: Reply,
}

impl Running {
    fn join(self) -> Result<Sample, String> {
        drop(self.task);
        let result = self.reply.try_lock().expect("worker joined").take();
        result.ok_or("transfer task did not report")?
    }
}

fn launch(job: Transfer, placement: Placement, source: Option<u32>) -> Result<Running, String> {
    let reply: Reply = Arc::new(TryLock::new(None));
    let ctx = (job, reply.clone());
    let name = "tlsbench/io";
    let task = match placement {
        Placement::Auto => task::spawn_near_with(name, source, ctx, worker),
        Placement::Any => task::spawn_with(name, ctx, worker),
        Placement::On(i) => task::spawn_on_with(name, cpu::CpuSet::one(i), ctx, worker),
        Placement::Caller => unreachable!(),
    }.ok_or("cannot start transfer task")?;
    Ok(Running { task, reply })
}

fn print_sample(out: &mut Output, source: Option<u32>, s: &Sample) {
    for times in s.marks.0.chunks(16) {
        let _ = write!(out, "marks");
        for stamp in times { let _ = write!(out, " {stamp}"); }
        let _ = writeln!(out);
    }
    let _ = writeln!(out, "tcp sample rx_start_ns={} rx_done_ns={} tx_start_ns={} tx_done_ns={}",
        s.rx_start, s.rx_done, s.tx_start, s.tx_done);
    let _ = writeln!(out, "rx_cpu={} rx_end={} app_cpu={} app_end={}",
        source.map_or(-1, i64::from), s.rx_end.map_or(-1, i64::from), s.app_cpu, s.app_end);
}

// One listener for all streams. Keep every worker joined even if an
// accept, connect, spawn or verification fails partway through the run.
fn parallel(nic: &Nic, port: u16, count: usize, side: Side, placement: Placement,
            mb: u64, rto_ms: u32, pattern: bool, start_ms: Option<u64>,
            out: &mut Output) -> Result<(), String> {
    let mut tasks = alloc::vec::Vec::new();
    tasks.try_reserve_exact(count).map_err(|_| "no room for workers")?;
    let listener = match side {
        Side::Listen => {
            let l = TcpListener::bind_bulk(nic, port, count).map_err(|e| alloc::format!("listen: {:?}", e))?;
            let _ = writeln!(out, "tlsbench: listening on port {} for {} TCP streams", port, count);
            Some(l)
        }
        Side::Connect(_) => None,
    };
    let deadline = boot_time_ns() / 1_000_000 + WAIT_MS;
    for _ in 0..count {
        let tcp = match side {
            Side::Listen => {
                let left = deadline.saturating_sub(boot_time_ns() / 1_000_000);
                if left == 0 { return Err(String::from("accept timed out")); }
                listener.as_ref().expect("listener").accept(left).ok_or("accept timed out")?
            }
            Side::Connect(ip) => TcpStream::connect_bulk(nic, ip, port).ok_or("connect failed")?,
        };
        let tcp = prepare(tcp, rto_ms)?;
        let source = tcp.rx_cpu();
        let (_, peer) = tcp.peer();
        let job = Transfer { side, tcp, total: mb * MB, oneway: true, pattern, start_ms, tls: None };
        tasks.push((source, peer, launch(job, placement, source)?));
    }
    drop(listener);
    let mut first = u64::MAX;
    let mut last = 0;
    for (i, (source, peer, running)) in tasks.into_iter().enumerate() {
        let s = running.join()?;
        first = first.min(s.tx_start);
        last = last.max(s.rx_done);
        let _ = writeln!(out, "stream={} peer_port={}", i, peer);
        print_sample(out, source, &s);
    }
    let _ = match side {
        Side::Listen => writeln!(out, "tlsbench: server verified {} streams of {} MB one way", count, mb),
        Side::Connect(_) => {
            // Use one initiator clock. Include the last confirmation
            // and any skew between senders, even on a short transfer.
            let span = last.saturating_sub(first);
            let mbps = u128::from(mb * MB) * count as u128 * 8000 / u128::from(span.max(1));
            writeln!(out, "tlsbench: client confirmed {} streams of {} MB one way, span_ns={} mbps={}",
                count, mb, span, mbps)
        }
    };
    Ok(())
}

pub fn run(args: &str, out: &mut Output) -> Result<(), String> {
    let mut side = None;
    let mut placement = None;
    let mut raw = false;
    let mut oneway = false;
    let mut streams = None;
    let mut pattern = false;
    let mut start_ms = None;
    let mut mb = DEFAULT_MB;
    let mut identity_path = None;
    let mut peer = None;
    let mut nic_name = String::from("eth3");
    let mut port = DEFAULT_PORT;
    let mut rto_ms = DEFAULT_RTO_MS;
    for word in args.split_whitespace() {
        if word == "listen" {
            if side.replace(Side::Listen).is_some() {
                return Err(String::from(USAGE));
            }
        } else if let Some(text) = word.strip_prefix("connect=") {
            let ip = netwire::parse_ipv4(text.as_bytes()).filter(|&ip| ip != 0).ok_or(USAGE)?;
            if side.replace(Side::Connect(ip)).is_some() {
                return Err(String::from(USAGE));
            }
        } else if let Some(text) = word.strip_prefix("cpu=") {
            if placement.is_some() {
                return Err(String::from(USAGE));
            }
            placement = Some(match text {
                "auto" => Placement::Auto,
                "caller" => Placement::Caller,
                "any" => Placement::Any,
                _ => Placement::On(text.parse().ok().filter(|&i| cpu::online_mask().contains(i))
                    .ok_or("cpu must be auto, caller, any or an online logical CPU")?),
            });
        } else if word == "pattern" && !pattern {
            pattern = true;
        } else if word == "oneway" && !oneway {
            oneway = true;
        } else if let Some(value) = word.strip_prefix("streams=") {
            if streams.is_some() { return Err(String::from(USAGE)); }
            streams = Some(value.parse::<usize>().ok().filter(|n| (1..=8).contains(n))
                .ok_or("streams is 1 to 8")?);
        } else if let Some(value) = word.strip_prefix("start_ms=") {
            if start_ms.is_some() { return Err(String::from(USAGE)); }
            start_ms = Some(value.parse::<u64>().map_err(|_| USAGE)?);
        } else if word == "raw" {
            raw = true;
        } else if let Some(text) = word.strip_prefix("mb=") {
            mb = text.parse().ok().filter(|mb| (1..=LONG_MB).contains(mb)).ok_or("mb is 1 to 131072")?;
        } else if let Some(text) = word.strip_prefix("id=") {
            identity_path = Some(String::from(text));
        } else if let Some(text) = word.strip_prefix("peer=") {
            peer = Some(parse_fingerprint(text).ok_or("peer is 64 hex digits")?);
        } else if let Some(text) = word.strip_prefix("nic=") {
            if text.is_empty() {
                return Err(String::from(USAGE));
            }
            nic_name = String::from(text);
        } else if let Some(text) = word.strip_prefix("port=") {
            port = text.parse().ok().filter(|&port| port != 0).ok_or("port is 1 to 65535")?;
        } else if let Some(text) = word.strip_prefix("rto=") {
            rto_ms = text.parse().ok().filter(|&ms| (20..=200).contains(&ms)).ok_or("rto is 20 to 200 ms")?;
        } else {
            return Err(String::from(USAGE));
        }
    }
    let side = side.ok_or(USAGE)?;
    let placement = placement.unwrap_or(Placement::Auto);
    let streams = streams.unwrap_or(1);
    if streams > 1 && (!raw || !oneway || matches!(placement, Placement::Caller)) {
        return Err(String::from("parallel streams require raw oneway and worker CPUs"));
    }
    if mb > MAX_MB && (!raw || !oneway || pattern) {
        return Err(String::from("large transfers require plain raw oneway"));
    }
    if pattern && !oneway { return Err(String::from("pattern requires raw oneway")); }
    if oneway && !raw { return Err(String::from("oneway requires raw TCP")); }
    if let Some(target) = start_ms {
        if !oneway || !matches!(side, Side::Connect(_)) {
            return Err(String::from("start_ms requires a one-way client"));
        }
        if target.saturating_sub(boot_time_ns() / 1_000_000) > WAIT_MS / 2 {
            return Err(String::from("start_ms exceeds five seconds from now"));
        }
    }
    if raw && (identity_path.is_some() || peer.is_some()) {
        return Err(String::from("id and peer belong to a TLS run, not raw TCP"));
    }
    let tls = if raw {
        None
    } else {
        let peer = peer.ok_or("peer=<the other host's fingerprint> is required for TLS")?;
        let path = identity_path.as_deref().unwrap_or(DEFAULT_IDENTITY);
        Some((load_identity(path)?, peer))
    };
    let nic = Nic::find(&nic_name).ok_or_else(|| alloc::format!("no NIC {}", nic_name))?;
    if streams > 1 {
        return parallel(&nic, port, streams, side, placement, mb, rto_ms, pattern, start_ms, out);
    }
    let total = mb * MB;
    let tcp = match side {
        Side::Listen => {
            let listener = TcpListener::bind_bulk(&nic, port, 1).map_err(|e| alloc::format!("listen: {:?}", e))?;
            let _ = writeln!(out, "tlsbench: {} listening on {}:{}, {} MB {}",
                             if raw { "raw TCP" } else { "TLS" }, nic_name, port, mb,
                             if oneway { "one way" } else { "each way" });
            listener.accept(WAIT_MS).ok_or("accept timed out")?
        }
        Side::Connect(ip) => TcpStream::connect_bulk(&nic, ip, port).ok_or("connect failed")?,
    };
    let tcp = prepare(tcp, rto_ms)?;
    let source = tcp.rx_cpu();
    let job = Transfer { side, tcp, total, oneway, pattern, start_ms, tls };
    let s = if matches!(placement, Placement::Caller) {
        transfer(job)?
    } else {
        launch(job, placement, source)?.join()?
    };
    let rx = rate(total, s.rx_done - s.rx_start);
    let tx = rate(total, s.tx_done - s.tx_start);
    let _ = match side {
        Side::Listen if oneway => writeln!(out, "tlsbench: server verified {} MB one way", mb),
        Side::Connect(_) if oneway => {
            let done = rate(total, s.rx_done - s.tx_start);
            writeln!(out, "tlsbench: client confirmed {} MB one way at {}.{} MB/s", mb, done.0, done.1)
        }
        Side::Listen => writeln!(out, "tlsbench: server received {} MB at {}.{} MB/s, sent at {}.{} MB/s",
            mb, rx.0, rx.1, tx.0, tx.1),
        Side::Connect(_) => writeln!(out, "tlsbench: client sent {} MB at {}.{} MB/s, received at {}.{} MB/s",
            mb, tx.0, tx.1, rx.0, rx.1),
    };
    print_sample(out, source, &s);
    Ok(())
}
