//! The world's TLS clients, for the kernel's TLS server (`tls::pinned::Server`, what
//! the host API serves over): the same rustls the server is built on, its
//! unbuffered client driven by hand over the world's TCP -- showing the key
//! the input chooses (the one the server lets in, a stranger's, or none),
//! speaking the version and offering the protocols it chooses, pinning the
//! server's key as `nosctl` does, and breaking the protocol where it says.
//!
//! A client that is let in says its lines, each once the one before has
//! come back as the server answers it ("ok " and the line), then says
//! goodbye: its close_notify, and its FIN -- or, given a `Talk`, says what
//! the talk says to, as it says to, and says goodbye when it is done: the
//! host API's clients, which speak HTTP.

use std::sync::{Arc, OnceLock};
use std::time::Duration;

use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::client::{Resumption, UnbufferedClientConnection};
use rustls::crypto::{verify_tls12_signature, verify_tls13_signature, WebPkiSupportedAlgorithms};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName, UnixTime};
use rustls::unbuffered::{ConnectionState, UnbufferedStatus};
use rustls::{ClientConfig, DigitallySignedStruct, Error, SignatureScheme};

use crate::machine::sched;
use crate::world::tcpm::Tcp;
use crate::world::Net;

/// Whose key a client shows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Who {
    /// The key the server lets in.
    Known,
    /// Another the host API lets in, for a client of the read role.
    Reader,
    /// One it does not.
    Stranger,
    /// None at all.
    Nobody,
    /// The known key's certificate, and a handshake signed by the
    /// stranger's: what a client that copied the certificate, and not the
    /// key, would show.
    Impostor,
}

/// The impostor's certificate and key, handed to rustls as they are --
/// `with_client_auth_cert` would refuse a key that is not its certificate's.
#[derive(Debug)]
struct Impostor(Arc<rustls::sign::CertifiedKey>);

impl rustls::client::ResolvesClientCert for Impostor {
    fn resolve(&self, _hints: &[&[u8]], _schemes: &[SignatureScheme]) -> Option<Arc<rustls::sign::CertifiedKey>> {
        Some(self.0.clone())
    }

    fn has_certs(&self) -> bool {
        true
    }
}

/// Where a client breaks the protocol.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Break {
    None,
    /// Not TLS at all: an HTTP request where the ClientHello would be.
    Garbage,
    /// Connects, and says nothing.
    Silent,
    /// Its ClientHello, and then its FIN.
    Cut,
    /// A bit of the record of its last line flipped.
    Tamper,
    /// TLS 1.2 alone.
    Tls12,
    /// A protocol the server does not speak, and no other.
    Alpn,
    /// Its goodbye -- close_notify and FIN -- with its last line, before
    /// the answers: it closed its side, and the server still answers.
    Bye,
}

/// What a client does.
#[derive(Clone, Debug)]
pub struct Plan {
    pub who: Who,
    pub brk: Break,
    /// The protocols it offers, in its order.
    pub alpn: Vec<&'static [u8]>,
    /// What it says once it is in: lines, each ending in a newline.
    pub lines: Vec<Vec<u8>>,
    /// The server's key it pins: the world's server's unless it says.
    pub pin: Option<[u8; 32]>,
}

/// What a client says once it is in, when it is not lines: asked each time
/// it may write, with everything the server has sent so far.
pub trait Talk {
    /// What to say now, if anything: each answer one record.
    fn next(&mut self, got: &[u8]) -> Option<Vec<u8>>;
    /// Whether it has said all it will, and says goodbye.
    fn done(&self, got: &[u8]) -> bool;
}

/// How a client's connection ended.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Ending {
    /// The server's close_notify, after the client's.
    Closed,
    /// rustls stopped: the server's alert, or what the client made of what
    /// it sent.
    Error(String),
    /// The connection reset or closed under it.
    Gone,
}

/// The keys the world's parties hold: P-256 secrets, and the certificates
/// web::x509 makes of them.
pub struct Keys {
    pub server: web::x509::Identity,
    pub known: web::x509::Identity,
    pub reader: web::x509::Identity,
    pub stranger: web::x509::Identity,
}

/// When every certificate here is valid: 2026 to 2050. Nobody looks.
const NOT_BEFORE: u64 = 1_767_225_600;
const NOT_AFTER: u64 = 2_524_608_000;

pub fn keys() -> &'static Keys {
    static KEYS: OnceLock<Keys> = OnceLock::new();
    KEYS.get_or_init(|| {
        let make = |secret: u8, name: &str, usage: web::x509::Usage, ips: &'static [[u8; 4]]| {
            let req = web::x509::Request { name, ips, dns: if usage == web::x509::Usage::Server { &["nos"] } else { &[] },
                                           serial: [secret; 16], not_before: NOT_BEFORE, not_after: NOT_AFTER, usage };
            web::x509::self_signed(&[secret; 32], &req).expect("a certificate of the world's own")
        };
        Keys {
            server: make(0x11, "nos 10.0.2.15", web::x509::Usage::Server, &[[10, 0, 2, 15]]),
            known: make(0x22, "panel", web::x509::Usage::Client, &[]),
            stranger: make(0x33, "stranger", web::x509::Usage::Client, &[]),
            reader: make(0x44, "viewer", web::x509::Usage::Client, &[]),
        }
    })
}

/// The server's key, as a client that pins it checks it.
#[derive(Debug)]
struct PinnedServer {
    key: [u8; 32],
    algs: WebPkiSupportedAlgorithms,
}

impl ServerCertVerifier for PinnedServer {
    fn verify_server_cert(&self, end_entity: &CertificateDer<'_>, _intermediates: &[CertificateDer<'_>],
                          _name: &ServerName<'_>, _ocsp: &[u8], _now: UnixTime) -> Result<ServerCertVerified, Error> {
        match tls::pinned::fingerprint(end_entity) {
            Some(k) if k == self.key => Ok(ServerCertVerified::assertion()),
            _ => Err(Error::InvalidCertificate(rustls::CertificateError::ApplicationVerificationFailure)),
        }
    }

    fn verify_tls12_signature(&self, message: &[u8], cert: &CertificateDer<'_>, dss: &DigitallySignedStruct)
                              -> Result<HandshakeSignatureValid, Error> {
        verify_tls12_signature(message, cert, dss, &self.algs)
    }

    fn verify_tls13_signature(&self, message: &[u8], cert: &CertificateDer<'_>, dss: &DigitallySignedStruct)
                              -> Result<HandshakeSignatureValid, Error> {
        verify_tls13_signature(message, cert, dss, &self.algs)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.algs.supported_schemes()
    }
}

#[derive(Debug)]
struct Clock;

impl rustls::time_provider::TimeProvider for Clock {
    fn current_time(&self) -> Option<UnixTime> {
        Some(UnixTime::since_unix_epoch(Duration::from_secs(sched::wall_secs())))
    }
}

fn config(plan: &Plan) -> Arc<ClientConfig> {
    let keys = keys();
    /* AES-GCM first, as a client with AES-NI asks -- the panel's Node,
     * nosctl's OpenSSL: the kernel's server takes its own order instead */
    let mut provider = rustls_rustcrypto::provider();
    provider.cipher_suites.sort_by_key(|s| tls::is_chacha20_poly1305(s.suite()));
    let provider = Arc::new(provider);
    let algs = provider.signature_verification_algorithms;
    let versions: &[&'static rustls::SupportedProtocolVersion] =
        if plan.brk == Break::Tls12 { &[&rustls::version::TLS12] } else { &[&rustls::version::TLS13] };
    let server = plan.pin.unwrap_or_else(|| {
        tls::pinned::fingerprint(&keys.server.cert).expect("the server's certificate")
    });
    let builder = ClientConfig::builder_with_details(provider.clone(), Arc::new(Clock))
        .with_protocol_versions(versions)
        .expect("versions the provider has")
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(PinnedServer { key: server, algs }));
    let id = match plan.who {
        Who::Known => Some(&keys.known),
        Who::Reader => Some(&keys.reader),
        Who::Stranger => Some(&keys.stranger),
        Who::Nobody | Who::Impostor => None,
    };
    let mut config = match (id, plan.who) {
        (Some(id), _) => builder
            .with_client_auth_cert(vec![CertificateDer::from(id.cert.clone())],
                                   PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(id.key.to_vec())))
            .expect("the world's own key"),
        (None, Who::Impostor) => {
            let key = provider.key_provider
                .load_private_key(PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(keys.stranger.key.to_vec())))
                .expect("the stranger's key");
            let certified = rustls::sign::CertifiedKey::new(vec![CertificateDer::from(keys.known.cert.clone())], key);
            builder.with_client_cert_resolver(Arc::new(Impostor(Arc::new(certified))))
        }
        (None, _) => builder.with_no_client_auth(),
    };
    config.alpn_protocols = plan.alpn.iter().map(|p| p.to_vec()).collect();
    config.resumption = Resumption::disabled();
    Arc::new(config)
}

/// How many turns one pump takes at most.
const TURNS: usize = 256;
const RECORD: usize = 16 * 1024 + 512;

/// One client: its connection's end in the world's TCP, and its session.
pub struct Client {
    pub ep: usize,
    pub plan: Plan,
    /// What it says, when it is not its plan's lines.
    pub talk: Option<Box<dyn Talk>>,
    conn: Option<UnbufferedClientConnection>,
    /// How much of what the connection received has been handed in.
    fed: usize,
    incoming: Vec<u8>,
    started: bool,
    /// Its handshake is done, as it sees it -- which, in TLS 1.3, is before
    /// the server has judged its key.
    pub up: bool,
    /// After the handshake, speak plain bytes on the TCP stream instead of
    /// TLS records (set with a cleartext-negotiated ALPN, for ipcnet's
    /// cleartext-after-handshake bulk links).
    pub plain_link: bool,
    /// On a `plain_link`, rustls has consumed every TLS record of the
    /// handshake and is past it: from then on `incoming` is the raw
    /// stream and goes straight to `got`, never back to rustls.
    raw_started: bool,
    /// On a `plain_link`, extra raw bytes to send in the very same TCP
    /// write as the first bytes `talk` produces (e.g. a Ping right after
    /// `Hello`, with no wait for the peer's `Hello`): set before the
    /// handshake. Empty by default.
    pub first_burst_extra: Vec<u8>,
    first_burst_sent: bool,
    pub lines_sent: usize,
    /// What the server said, decrypted.
    pub got: Vec<u8>,
    pub said_bye: bool,
    pub ending: Option<Ending>,
    tampered: bool,
    /// Whether the suite it agreed on was held to the server's order.
    suite_held: bool,
    /// When it connected.
    pub at: u64,
}

impl Client {
    pub fn new(ep: usize, plan: Plan) -> Client {
        let conn = match plan.brk {
            Break::Garbage | Break::Silent => None,
            _ => Some(UnbufferedClientConnection::new(config(&plan), ServerName::try_from("nos").expect("a name")
                                                         .to_owned()).expect("a client connection")),
        };
        Client { ep, plan, talk: None, conn, fed: 0, incoming: Vec::new(), started: false, up: false, lines_sent: 0,
                 got: Vec::new(), said_bye: false, ending: None, tampered: false, suite_held: false,
                 plain_link: false, raw_started: false, first_burst_extra: Vec::new(),
                 first_burst_sent: false, at: sched::now() }
    }

    /// A client that says what `talk` says.
    pub fn talking(ep: usize, plan: Plan, talk: Box<dyn Talk>) -> Client {
        let mut c = Client::new(ep, plan);
        c.talk = Some(talk);
        c
    }

    pub fn over(&self) -> bool {
        self.ending.is_some()
    }

    /// What it expects back: each of its lines, as the server answers it.
    pub fn answers(&self) -> Vec<u8> {
        self.answers_of(self.plan.lines.len())
    }

    /// The answers to its first `k` lines.
    pub fn answers_of(&self, k: usize) -> Vec<u8> {
        self.plan.lines[..k].iter().flat_map(|l| [b"ok ".as_slice(), l.as_slice()].concat()).collect()
    }

    /// The line it tampers with: its last.
    fn tamper_at(&self) -> Option<usize> {
        (self.plan.brk == Break::Tamper).then(|| self.plan.lines.len().saturating_sub(1))
    }

    fn raw(tcp: &mut Tcp, net: &mut Net, ep: usize, bytes: &[u8]) {
        tcp.eps[ep].write_bytes(bytes);
        tcp.output(net, ep);
    }

    /// The connection is up: what the client says first.
    pub fn start(&mut self, tcp: &mut Tcp, net: &mut Net) {
        if self.started {
            return;
        }
        self.started = true;
        match self.plan.brk {
            Break::Garbage => Self::raw(tcp, net, self.ep, b"GET / HTTP/1.1\r\nHost: nos\r\n\r\n"),
            Break::Silent => {}
            _ => {
                self.turns(tcp, net);
                if self.plan.brk == Break::Cut {
                    tcp.close(net, self.ep);
                }
            }
        }
    }

    /// What the server sent since the last call, taken in and answered.
    pub fn pump(&mut self, tcp: &mut Tcp, net: &mut Net) {
        let Some(data) = tcp.eps[self.ep].data.as_ref() else { return };
        if data.rx.len() > self.fed {
            self.incoming.extend_from_slice(&data.rx[self.fed..]);
            self.fed = data.rx.len();
        }
        let unread = tcp.eps[self.ep].unread;
        if unread != 0 {
            tcp.read(net, self.ep, unread);
        }
        if self.ending.is_none() && self.started && self.plan.brk != Break::Cut {
            self.turns(tcp, net);
        }
    }

    fn turns(&mut self, tcp: &mut Tcp, net: &mut Net) {
        if self.plain_link && self.up {
            self.plain_turns(tcp, net);
            return;
        }
        let want = self.answers().len();
        /* How much has to have come back before each line is said */
        let before: Vec<usize> = (0..self.plan.lines.len()).map(|k| self.answers_of(k).len()).collect();
        let tamper_at = self.tamper_at();
        let Some(conn) = self.conn.as_mut() else { return };
        for _ in 0..TURNS {
            let UnbufferedStatus { mut discard, state } = conn.process_tls_records(&mut self.incoming);
            let mut stop = false;
            match state {
                Err(e) => {
                    self.ending = Some(Ending::Error(format!("{:?}", e)));
                    stop = true;
                }
                Ok(ConnectionState::ReadTraffic(mut traffic)) => {
                    while let Some(record) = traffic.next_record() {
                        match record {
                            Ok(record) => {
                                discard += record.discard;
                                self.got.extend_from_slice(record.payload);
                            }
                            Err(e) => {
                                self.ending = Some(Ending::Error(format!("{:?}", e)));
                                stop = true;
                                break;
                            }
                        }
                    }
                }
                Ok(ConnectionState::EncodeTlsData(mut encoder)) => {
                    let mut buf = vec![0u8; 4 * RECORD];
                    match encoder.encode(&mut buf) {
                        Ok(n) => Self::raw(tcp, net, self.ep, &buf[..n]),
                        Err(e) => {
                            self.ending = Some(Ending::Error(format!("{:?}", e)));
                            stop = true;
                        }
                    }
                }
                Ok(ConnectionState::TransmitTlsData(transmit)) => transmit.done(),
                Ok(ConnectionState::WriteTraffic(mut writer)) => {
                    self.up = true;
                    if self.plain_link {
                        /* Plain framing from here: nothing more is
                         * encrypted into this socket, and the raw loop
                         * below says what `talk` has. */
                        stop = true;
                    } else if let Some(talk) = self.talk.as_mut() {
                        if let Some(bytes) = talk.next(&self.got) {
                            let mut buf = vec![0u8; bytes.len() + 512];
                            match writer.encrypt(&bytes, &mut buf) {
                                Ok(n) => Self::raw(tcp, net, self.ep, &buf[..n]),
                                Err(e) => {
                                    self.ending = Some(Ending::Error(format!("{:?}", e)));
                                    stop = true;
                                }
                            }
                        } else if !self.said_bye && talk.done(&self.got) {
                            self.said_bye = true;
                            let mut buf = vec![0u8; 512];
                            if let Ok(n) = writer.queue_close_notify(&mut buf) {
                                Self::raw(tcp, net, self.ep, &buf[..n]);
                            }
                            tcp.close(net, self.ep);
                        } else {
                            stop = true;
                        }
                    } else if self.lines_sent < self.plan.lines.len() && self.got.len() >= before[self.lines_sent] {
                        let line = self.plan.lines[self.lines_sent].clone();
                        let mut buf = vec![0u8; line.len() + 512];
                        match writer.encrypt(&line, &mut buf) {
                            Ok(n) => {
                                if tamper_at == Some(self.lines_sent) && !self.tampered {
                                    self.tampered = true;
                                    buf[n - 1] ^= 0x01;
                                }
                                Self::raw(tcp, net, self.ep, &buf[..n]);
                                self.lines_sent += 1;
                                if self.plan.brk == Break::Bye && self.lines_sent == self.plan.lines.len() {
                                    self.said_bye = true;
                                    let mut bye = vec![0u8; 512];
                                    if let Ok(n) = writer.queue_close_notify(&mut bye) {
                                        Self::raw(tcp, net, self.ep, &bye[..n]);
                                    }
                                    tcp.close(net, self.ep);
                                }
                            }
                            Err(e) => {
                                self.ending = Some(Ending::Error(format!("{:?}", e)));
                                stop = true;
                            }
                        }
                    } else if !self.said_bye && self.lines_sent == self.plan.lines.len() && self.got.len() >= want {
                        /* Every answer back: goodbye */
                        self.said_bye = true;
                        let mut buf = vec![0u8; 512];
                        if let Ok(n) = writer.queue_close_notify(&mut buf) {
                            Self::raw(tcp, net, self.ep, &buf[..n]);
                        }
                        tcp.close(net, self.ep);
                    } else {
                        stop = true;
                    }
                }
                Ok(ConnectionState::PeerClosed) | Ok(ConnectionState::Closed) => {
                    self.ending = Some(Ending::Closed);
                    stop = true;
                }
                Ok(_) => stop = true,
            }
            if discard != 0 {
                self.incoming.drain(..discard);
            }
            /* The kernel's server holds a client to its own order, whatever
             * the client's -- this one's puts AES-GCM first */
            if self.up && !self.suite_held {
                self.suite_held = true;
                let suite = conn.negotiated_cipher_suite().map(|s| s.suite());
                if suite != Some(rustls::CipherSuite::TLS13_CHACHA20_POLY1305_SHA256) {
                    panic!("invariant: the kernel's server agreed on {:?} with a client that puts AES-GCM first, \
                            not its own first, ChaCha20-Poly1305", suite);
                }
            }
            if stop {
                break;
            }
        }
    }

    /// The loop once `plain_link` is up: raw TCP bytes from the server into
    /// `got`, and what `talk` says straight onto the TCP stream -- `Hello`
    /// and `ipcwire` frames with no TLS record around them. Whatever raw
    /// bytes `process_tls_records` left in `incoming` at the handshake's end
    /// are read first, none lost.
    fn plain_turns(&mut self, tcp: &mut Tcp, net: &mut Net) {
        if self.ending.is_some() {
            return;
        }
        if !self.raw_started {
            /* A plain client is `up` before the server has judged its key:
             * the server may still send an encrypted alert (`0x17` record)
             * and end, or finish its TLS flight, before it sends raw
             * `ipcwire` frames. At a TLS record boundary a raw `ipcwire`
             * frame never starts with `0x17` (`Kind` is 1..=9 and bytes
             * 1..=3 are zero). Drain complete TLS records through rustls
             * itself -- honouring its `discard` and its `Err`, as `turns`
             * does -- until a raw frame header is at the head of what is
             * left. Only what follows that point is put into `got`, the
             * raw stream `talk` reads. Outgoing `talk` bytes are sent raw
             * from the start (`turns` already stopped encrypting on
             * `plain_link`), so this never waits on the peer's raw `Hello`
             * before saying our own. */
            for _ in 0..TURNS {
                if self.incoming.len() >= 4 && matches!(self.incoming[0], 1..=9)
                    && self.incoming[1..4] == [0, 0, 0]
                {
                    self.raw_started = true;
                    break;
                }
                if self.incoming.first() != Some(&0x17u8) {
                    if self.incoming.len() >= 4 {
                        self.ending = Some(Ending::Error(String::from("not a TLS record and not an ipcwire head")));
                        return;
                    }
                    break;
                }
                if self.incoming.len() < 5 {
                    break;
                }
                let rlen = 5 + usize::from(u16::from_be_bytes([self.incoming[3], self.incoming[4]]));
                if self.incoming.len() < rlen {
                    break;
                }
                let head0 = self.incoming[0];
                let Some(conn) = self.conn.as_mut() else { return };
                let UnbufferedStatus { mut discard, state } = conn.process_tls_records(&mut self.incoming);
                match state {
                    Err(e) => {
                        self.ending = Some(Ending::Error(format!("{:?}", e)));
                        return;
                    }
                    Ok(ConnectionState::ReadTraffic(mut traffic)) => {
                        while let Some(r) = traffic.next_record() {
                            match r {
                                Ok(record) => {
                                    discard += record.discard;
                                    if !record.payload.is_empty() {
                                        panic!("invariant: a decrypted TLS payload from the server on a cleartext-negotiated bulk link");
                                    }
                                }
                                Err(e) => {
                                    self.ending = Some(Ending::Error(format!("{:?}", e)));
                                    return;
                                }
                            }
                        }
                    }
                    Ok(ConnectionState::PeerClosed) | Ok(ConnectionState::Closed) => {
                        self.ending = Some(Ending::Closed);
                        return;
                    }
                    Ok(_) => {}
                }
                if discard != 0 {
                    self.incoming.drain(..discard);
                }
                if discard == 0 {
                    self.ending = Some(Ending::Error(format!("tls record head {:#x} not consumed after the handshake", head0)));
                    return;
                }
            }
        }
        if self.raw_started && !self.incoming.is_empty() {
            self.got.append(&mut self.incoming);
        }
        for _ in 0..TURNS {
            if tcp.eps[self.ep].st == crate::world::tcpm::S::CloseWait {
                /* The peer's FIN: no more bytes will come on this stream --
                 * EOF, as `Read::End` is on a link's socket. */
                self.ending = Some(Ending::Closed);
                tcp.close(net, self.ep);
                return;
            }
            if !tcp.eps[self.ep].open() || tcp.eps[self.ep].reset.is_some() {
                self.ending = Some(Ending::Gone);
                return;
            }
            let Some(talk) = self.talk.as_mut() else { return };
            match talk.next(&self.got) {
                Some(bytes) => {
                    if !self.first_burst_sent && !self.first_burst_extra.is_empty() {
                        let mut both = bytes;
                        both.extend_from_slice(&self.first_burst_extra);
                        self.first_burst_sent = true;
                        Self::raw(tcp, net, self.ep, &both);
                    } else {
                        self.first_burst_sent = true;
                        Self::raw(tcp, net, self.ep, &bytes);
                    }
                }
                None => return,
            }
        }
    }

}
