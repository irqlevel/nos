use super::{rate, send_all, BenchWrite, ALPN, CHUNK, DEFAULT_MB, MAX_MB, MB, WAIT_MS};
use alloc::string::String;
use alloc::vec;
use core::fmt::Write;
use kcore::cmd::Output;
use kcore::net::Nic;
use kcore::tcp::{TcpListener, TcpStream, RECV_TIMEOUT};
use kcore::time::boot_time_ns;
use tls::pinned::{Client, ClientStream, Fingerprint, Flush, Read, Recv, Server, ServerStream, Socket, HANDSHAKE_MS};
use zeroize::Zeroizing;

const USAGE: &str = "tlsbench [mb=16] [raw] listen|connect=IP [id=/etc/ipc/tls/identity.pem] \
                     [peer=64hex] [nic=eth3] [port=39241] [rto=20]";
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

fn receive_all(stream: &mut NetStream, total: u64) -> Result<(), String> {
    let mut buf = vec![0u8; CHUNK];
    let mut got = 0u64;
    while got < total {
        match stream.read(&mut buf) {
            Read::Data(n) => {
                const WORD: u64 = 0x5A5A_5A5A_5A5A_5A5A;
                let mut words = buf[..n].chunks_exact(8);
                let bad = words.by_ref().any(|word| u64::from_ne_bytes(word.try_into().unwrap()) != WORD)
                    || words.remainder().iter().any(|&b| b != 0x5A);
                if bad {
                    return Err(String::from("the received bytes differ"));
                }
                got += n as u64;
            }
            other => return Err(alloc::format!("reading ended {:?} at {} of {} bytes", other, got, total)),
        }
    }
    Ok(())
}

fn serve(mut stream: NetStream, total: u64, out: &mut Output) -> Result<(), String> {
    let read_start = boot_time_ns();
    receive_all(&mut stream, total)?;
    let read_done = boot_time_ns();
    let write_start = boot_time_ns();
    if !send_all(&mut stream, total) {
        return Err(String::from("the server's sending failed"));
    }
    let write_done = boot_time_ns();
    stream.close();
    let up = rate(total, read_done - read_start);
    let down = rate(total, write_done - write_start);
    let _ = writeln!(out, "tlsbench: server received {} MB at {}.{} MB/s, sent at {}.{} MB/s",
                     total / MB, up.0, up.1, down.0, down.1);
    Ok(())
}

fn connect(mut stream: NetStream, total: u64, out: &mut Output) -> Result<(), String> {
    let write_start = boot_time_ns();
    if !send_all(&mut stream, total) {
        return Err(String::from("the client's sending failed"));
    }
    let write_done = boot_time_ns();
    let read_start = boot_time_ns();
    receive_all(&mut stream, total)?;
    let read_done = boot_time_ns();
    stream.close();
    let up = rate(total, write_done - write_start);
    let down = rate(total, read_done - read_start);
    let _ = writeln!(out, "tlsbench: client sent {} MB at {}.{} MB/s, received at {}.{} MB/s",
                     total / MB, up.0, up.1, down.0, down.1);
    Ok(())
}

pub fn run(args: &str, out: &mut Output) -> Result<(), String> {
    let mut side = None;
    let mut raw = false;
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
        } else if word == "raw" {
            raw = true;
        } else if let Some(text) = word.strip_prefix("mb=") {
            mb = text.parse().ok().filter(|mb| (1..=MAX_MB).contains(mb)).ok_or("mb is 1 to 1024")?;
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
    if raw && (identity_path.is_some() || peer.is_some()) {
        return Err(String::from("id and peer belong to a TLS run, not raw TCP"));
    }
    let identity = if raw {
        None
    } else {
        let path = identity_path.as_deref().unwrap_or(DEFAULT_IDENTITY);
        Some(load_identity(path)?)
    };
    if !raw && peer.is_none() {
        return Err(String::from("peer=<the other host's fingerprint> is required for TLS"));
    }
    let nic = Nic::find(&nic_name).ok_or_else(|| alloc::format!("no NIC {}", nic_name))?;
    let total = mb * MB;
    match side {
        Side::Listen => {
            let listener = TcpListener::bind_bulk(&nic, port, 1).map_err(|e| alloc::format!("listen: {:?}", e))?;
            let _ = writeln!(out, "tlsbench: {} listening on {}:{}, {} MB each way",
                             if raw { "raw TCP" } else { "TLS" }, nic_name, port, mb);
            let tcp = listener.accept(WAIT_MS).ok_or("accept timed out")?;
            drop(listener);
            let tcp = prepare(tcp, rto_ms)?;
            let stream = match identity {
                Some(id) => server_session(&id, peer.expect("checked above"), tcp)?,
                None => NetStream::raw(tcp),
            };
            serve(stream, total, out)
        }
        Side::Connect(ip) => {
            let tcp = TcpStream::connect_bulk(&nic, ip, port).ok_or("connect failed")?;
            let tcp = prepare(tcp, rto_ms)?;
            let stream = match identity {
                Some(id) => client_session(&id, peer.expect("checked above"), tcp, ip)?,
                None => NetStream::raw(tcp),
            };
            connect(stream, total, out)
        }
    }
}
