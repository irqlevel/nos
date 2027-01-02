//! Pinned TLS 1.3, a bounded HTTP/1.1 exchange and job records.
use super::*;
use config::{Context, Host};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{verify_tls13_signature, WebPkiSupportedAlgorithms};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName, UnixTime};
use rustls::{ClientConfig, ClientConnection, DigitallySignedStruct, SignatureScheme, StreamOwned};
use std::fs::{self, OpenOptions};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::Path;
use std::sync::Arc;
use web::x509;
use zeroize::Zeroizing;

pub const REPLY: Limits = Limits {
    bytes: 4 * 1024 * 1024,
    depth: 24,
    values: 128 * 1024,
    members: 2048,
    string: 1024 * 1024,
};
const HEADER: usize = 16 * 1024;
pub fn fingerprint(der: &[u8]) -> Result<String> {
    let d = CertificateDer::from(der);
    let parsed = webpki::EndEntityCert::try_from(&d).map_err(|_| "invalid certificate")?;
    Ok(codec::hex(&x509::sha256(
        parsed.subject_public_key_info().as_ref(),
    )))
}
pub fn cert(path: &str) -> Result<Vec<u8>> {
    x509::pem_decode("CERTIFICATE", &fs::read_to_string(path)?)
        .ok_or_else(|| "expected a PEM certificate".into())
}
pub fn random<const N: usize>() -> Result<[u8; N]> {
    let mut bytes = [0; N];
    getrandom::getrandom(&mut bytes).map_err(|e| e.to_string())?;
    Ok(bytes)
}
pub fn private_dir(dir: &Path) -> Result<()> {
    if !dir.as_os_str().is_empty() {
        fs::DirBuilder::new()
            .mode(0o700)
            .recursive(true)
            .create(dir)?
    }
    Ok(())
}
pub fn keygen(name: &str, dir: &str) -> Result<()> {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(|_| "check the workstation clock")?
        .as_secs();
    let secret = Zeroizing::new(random()?);
    let req = x509::Request {
        name,
        ips: &[],
        dns: &[],
        serial: random()?,
        not_before: now.saturating_sub(300),
        not_after: now + 825 * 86400,
        usage: x509::Usage::Client,
    };
    let identity =
        x509::self_signed(&secret, &req).map_err(|_| "could not create client identity")?;
    let pin = fingerprint(&identity.cert)?;
    let dir = Path::new(dir);
    private_dir(dir)?;
    let key = dir.join(format!("{name}.key"));
    let crt = dir.join(format!("{name}.crt"));
    let pem = |label, b: &[u8]| x509::pem(label, b).map_err(|_| "could not encode PEM");
    let key_bytes = Zeroizing::new(pem("PRIVATE KEY", &identity.key)?);
    let crt_bytes = pem("CERTIFICATE", &identity.cert)?;
    let create = |p: &Path| {
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(p)
    };
    let mut k = create(&key)?;
    let mut c = match create(&crt) {
        Ok(c) => c,
        Err(e) => {
            let _ = fs::remove_file(&key);
            return Err(e.into());
        }
    };
    k.write_all(key_bytes.as_bytes())?;
    k.sync_all()?;
    c.write_all(crt_bytes.as_bytes())?;
    c.sync_all()?;
    println!("{pin} {} {}", key.display(), crt.display());
    Ok(())
}

#[derive(Debug)]
struct Pin {
    key: String,
    algs: WebPkiSupportedAlgorithms,
}
type Verified<T> = std::result::Result<T, rustls::Error>;
impl ServerCertVerifier for Pin {
    fn verify_server_cert(
        &self,
        cert: &CertificateDer<'_>,
        _: &[CertificateDer<'_>],
        _: &ServerName<'_>,
        _: &[u8],
        _: UnixTime,
    ) -> Verified<ServerCertVerified> {
        if fingerprint(cert).is_ok_and(|s| s == self.key) {
            Ok(ServerCertVerified::assertion())
        } else {
            Err(rustls::Error::General("host key does not match pin".into()))
        }
    }
    fn verify_tls12_signature(
        &self,
        _: &[u8],
        _: &CertificateDer<'_>,
        _: &DigitallySignedStruct,
    ) -> Verified<HandshakeSignatureValid> {
        Err(rustls::Error::General("TLS 1.3 required".into()))
    }
    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        sig: &DigitallySignedStruct,
    ) -> Verified<HandshakeSignatureValid> {
        verify_tls13_signature(message, cert, sig, &self.algs)
    }
    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.algs.supported_schemes()
    }
}
pub fn credentials(ctx: &Context, pin: &str) -> Result<ClientConfig> {
    let file = fs::File::open(&ctx.key)?;
    if file.metadata()?.permissions().mode() & 0o077 != 0 {
        return Err("client key must be private (chmod 600)".into());
    }
    let mut key = Zeroizing::new(String::new());
    file.take(65536).read_to_string(&mut key)?;
    let key = x509::pem_decode("PRIVATE KEY", &key).ok_or("expected a PKCS#8 client key")?;
    let provider = rustls_rustcrypto::provider();
    let verifier = Pin {
        key: pin.into(),
        algs: provider.signature_verification_algorithms,
    };
    let mut cfg = ClientConfig::builder_with_provider(Arc::new(provider))
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(|e| e.to_string())?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(verifier))
        .with_client_auth_cert(
            vec![CertificateDer::from(cert(&ctx.cert)?)],
            PrivateKeyDer::Pkcs8(key.into()),
        )
        .map_err(|e| e.to_string())?;
    cfg.alpn_protocols = vec![b"nos-api/1".to_vec(), b"http/1.1".to_vec()];
    Ok(cfg)
}

pub struct Socket {
    pub tcp: TcpStream,
    pub until: Instant,
}
fn left(end: Instant) -> io::Result<Duration> {
    end.checked_duration_since(Instant::now())
        .filter(|d| !d.is_zero())
        .ok_or_else(|| io::ErrorKind::TimedOut.into())
}
impl Read for Socket {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        self.tcp.set_read_timeout(Some(left(self.until)?))?;
        self.tcp.read(out)
    }
}
impl Write for Socket {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.tcp.set_write_timeout(Some(left(self.until)?))?;
        self.tcp.write(bytes)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.tcp.flush()
    }
}
pub struct Api {
    pub io: BufReader<StreamOwned<ClientConnection, Socket>>,
    pub authority: String,
    pub host: V,
    pub name: String,
}
pub struct Head {
    pub status: u16,
    pub length: Option<usize>,
    pub accept: Option<String>,
}
fn header(reader: &mut impl BufRead) -> Result<Head> {
    let mut remaining = HEADER as u64;
    let mut line = || -> Result<String> {
        let mut s = String::new();
        let n = reader.by_ref().take(remaining).read_line(&mut s)?;
        if !s.ends_with("\r\n") {
            return Err("truncated or oversized HTTP header".into());
        }
        remaining -= n as u64;
        s.truncate(n - 2);
        Ok(s)
    };
    let status = line()?;
    let status = status
        .strip_prefix("HTTP/1.1 ")
        .and_then(|s| s.split_ascii_whitespace().next())
        .and_then(|s| s.parse().ok())
        .ok_or("invalid HTTP status")?;
    let mut head = Head {
        status,
        length: None,
        accept: None,
    };
    loop {
        let l = line()?;
        if l.is_empty() {
            return Ok(head);
        }
        let (key, value) = l.split_once(':').ok_or("invalid header")?;
        match key.to_ascii_lowercase().as_str() {
            "transfer-encoding" => return Err("unsupported HTTP transfer encoding".into()),
            "content-length" if head.length.is_none() => {
                head.length = Some(
                    value
                        .trim()
                        .parse()
                        .ok()
                        .filter(|n| *n <= REPLY.bytes)
                        .ok_or("invalid or excessive body length")?,
                )
            }
            "sec-websocket-accept" if head.accept.is_none() => {
                head.accept = Some(value.trim().to_owned())
            }
            "content-length" | "sec-websocket-accept" => {
                return Err("duplicate response header".into())
            }
            _ => {}
        }
    }
}
impl Api {
    pub fn connect(ctx: &Context, h: &Host, end: Instant) -> Result<Self> {
        Self::connect_candidate(ctx, h, end, false)
    }

    pub fn connect_candidate(
        ctx: &Context,
        h: &Host,
        end: Instant,
        alternatives: bool,
    ) -> Result<Self> {
        let (name, port) = h.address()?;
        let cfg = Arc::new(credentials(ctx, &h.pin)?);
        let server_name =
            ServerName::try_from(name.to_owned()).map_err(|_| "invalid server name")?;
        // The listener resets excess concurrent handshakes. Stagger a
        // bounded retry here, before any HTTP request can have been sent.
        // Neither TLS verification errors nor failed writes are retried.
        let mut retries = 0;
        // A long job timeout should not leave every client blocked on
        // the first offline seed. Only bound connection establishment.
        // Pinned destinations and the final candidate keep their budget.
        let connect_end = if alternatives {
            end.min(Instant::now() + Duration::from_secs(2))
        } else {
            end
        };
        let io = 'dial: loop {
            left(connect_end)?;
            let mut conn = ClientConnection::new(cfg.clone(), server_name.clone())
                .map_err(|e| e.to_string())?;
            let tcp = dial(name, port, connect_end)?;
            let mut sock = Socket {
                tcp,
                until: connect_end,
            };
            while conn.is_handshaking() {
                if let Err(e) = conn.complete_io(&mut sock) {
                    if retries == 3
                        || !matches!(
                            e.kind(),
                            io::ErrorKind::ConnectionReset | io::ErrorKind::BrokenPipe
                        )
                    {
                        return Err(e.into());
                    }
                    let delay =
                        Duration::from_millis((80 << retries) + u64::from(random::<1>()?[0]) / 2);
                    if left(connect_end)? <= delay {
                        return Err(e.into());
                    }
                    retries += 1;
                    drop(sock);
                    std::thread::sleep(delay);
                    continue 'dial;
                }
            }
            sock.until = end;
            break BufReader::new(StreamOwned::new(conn, sock));
        };
        let mut api = Self {
            io,
            authority: h.endpoint[8..].to_string(),
            host: V::Null,
            name: h.name.clone(),
        };
        api.verify_host(h)?;
        Ok(api)
    }

    fn verify_host(&mut self, h: &Host) -> Result<()> {
        let host = self.get("/v1/host")?;
        let id = host.field("id")?;
        if host.at("api").as_u64() != Some(1)
            || host.field("key")? != h.pin
            || (!h.id.is_empty() && h.id != id)
        {
            return Err("unsupported API or changed host identity".into());
        }
        host.at("client").field("name")?;
        if !matches!(host.at("client").field("role")?, "admin" | "read") {
            return Err("unknown API role".into());
        }
        self.host = host;
        Ok(())
    }
}
fn dial(name: &str, port: u16, end: Instant) -> Result<TcpStream> {
    let mut last = io::Error::other("no addresses");
    for addr in (name, port).to_socket_addrs()? {
        match TcpStream::connect_timeout(&addr, left(end)?) {
            Ok(tcp) => {
                tcp.set_nodelay(true)?;
                return Ok(tcp);
            }
            Err(e) => last = e,
        }
    }
    Err(last.into())
}
impl Api {
    pub fn head(&mut self, request: &[u8]) -> Result<Head> {
        self.io.get_mut().write_all(request)?;
        self.io.get_mut().flush()?;
        header(&mut self.io)
    }
    fn request(&mut self, path: &str, params: Option<&V>, write: bool) -> Result<V> {
        if !path.starts_with("/v1/") || !path.bytes().all(|c| c.is_ascii_graphic()) {
            return Err("invalid API path".into());
        }
        let mut req = if let Some(v) = params {
            let body = v.json();
            parse(body.as_bytes(), &Limits::PARAMS)?;
            format!("POST {path} HTTP/1.1\r\nHost: {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",self.authority,body.len())
        } else {
            format!("GET {path} HTTP/1.1\r\nHost: {}\r\n\r\n", self.authority)
        };
        let mut response = || -> Result<(u16, V)> {
            let head = self.head(req.as_bytes())?;
            let mut data = vec![0; head.length.ok_or("missing Content-Length")?];
            self.io.read_exact(&mut data)?;
            Ok((
                head.status,
                if data.is_empty() {
                    V::Null
                } else {
                    parse(&data, &REPLY)?
                },
            ))
        };
        let result = response();
        zeroize::Zeroize::zeroize(&mut req);
        let (status, v) = result.map_err(|e| {
            if write {
                Error(
                    4,
                    format!(
                        "{} {path} outcome unknown, inspect before retrying ({})",
                        self.name, e.1
                    ),
                )
            } else {
                e
            }
        })?;
        if !(200..300).contains(&status) {
            return Err(Error(1, format!("HTTP {status} {}", v.json())));
        }
        Ok(v)
    }
    pub fn get(&mut self, path: &str) -> Result<V> {
        self.request(path, None, false)
    }
    pub fn call(&mut self, provider: &str, method: &str, params: &V, kind: &str) -> Result<V> {
        let route = if kind == "job" { "jobs" } else { "call" };
        self.request(
            &format!("/v1/{route}/{}/{}", label(provider)?, label(method)?),
            Some(params),
            kind != "read",
        )
    }
    pub fn cancel(&mut self, id: u64) -> Result<V> {
        self.request(&format!("/v1/jobs/{id}/cancel"), Some(&obj!()), true)
    }
    pub fn follow(&mut self, id: u64) -> Result<V> {
        self.follow_checked(id, None, false)
    }

    pub fn follow_checked(
        &mut self,
        id: u64,
        expected: Option<(&str, &str)>,
        poll: bool,
    ) -> Result<V> {
        let mut since = 0;
        loop {
            let rec = self
                .get(&format!("/v1/jobs/{id}?notes_since={since}"))
                .map_err(|e| Error(4, format!("inspect {} job {id} ({})", self.name, e.1)))?;
            if let Some((provider, method)) = expected {
                if rec.at("id").as_u64() != Some(id)
                    || rec.text("provider") != provider
                    || rec.text("method") != method
                {
                    return Err(Error(4, "job identity changed".into()));
                }
            }
            if poll {
                // A background worker never prints job logs or embeds
                // the result in diagnostics. Both can contain secrets.
                return match (rec.text("state"), rec.text("status")) {
                    ("done", "") => Err(Error(4, "missing terminal job status".into())),
                    ("done", "ok") => Ok(rec),
                    ("done", _) => Err(Error(1, format!("job {id} failed"))),
                    _ => Err(Error(5, "job pending".into())),
                };
            }
            for note in rec.at("notes").as_list().unwrap_or_default() {
                let seq = note.at("seq").as_u64().unwrap_or(since);
                if seq > since {
                    eprintln!("job {id} lost {} log entries", seq - since);
                }
                since = seq.saturating_add(1);
                eprintln!("  {seq:4} {}", note.text("text"))
            }
            since = rec.at("notes_next").as_u64().unwrap_or(since);
            if rec.text("state") == "done" {
                if rec.text("status").is_empty() {
                    return Err(Error(4, "missing terminal job status".into()));
                }
                if rec.text("status") != "ok" {
                    return Err(Error(1, rec.json()));
                }
                return Ok(rec);
            }
            std::thread::sleep(Duration::from_millis(500));
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn bounds() {
        for value in [
            "4194305",
            "4\r\nContent-Length: 4",
            "-1",
            "1\r\nTransfer-Encoding: chunked",
        ] {
            let h = format!("HTTP/1.1 200 OK\r\nContent-Length: {value}\r\n\r\n");
            assert!(header(&mut h.as_bytes()).is_err())
        }
        assert!(header(&mut vec![b'a'; HEADER + 1].as_slice()).is_err());
    }
}
