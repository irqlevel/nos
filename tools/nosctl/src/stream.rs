//! api.ko streams use complete text messages and unmasked server frames.
use super::*;
use api::{random, Api};
use base64ct::{Base64, Encoding};
use std::io::{self, IsTerminal, Read, Write};
use std::os::fd::AsRawFd;

struct Terminal(libc::termios);
impl Terminal {
    fn raw() -> Result<Option<Self>> {
        if !io::stdin().is_terminal() {
            return Ok(None);
        }
        let mut saved = std::mem::MaybeUninit::uninit();
        // SAFETY: tcgetattr initializes the whole termios on success. Both
        // settings passed to libc live through the synchronous calls.
        unsafe {
            if libc::tcgetattr(0, saved.as_mut_ptr()) < 0 {
                return Err(io::Error::last_os_error().into());
            }
            let saved = saved.assume_init();
            let mut raw = saved;
            libc::cfmakeraw(&mut raw);
            if libc::tcsetattr(0, libc::TCSADRAIN, &raw) < 0 {
                return Err(io::Error::last_os_error().into());
            }
            Ok(Some(Self(saved)))
        }
    }
}
impl Drop for Terminal {
    fn drop(&mut self) {
        // SAFETY: the saved settings belong to stdin and are live here.
        unsafe {
            libc::tcsetattr(0, libc::TCSADRAIN, &self.0);
        }
    }
}
fn send(api: &mut Api, opcode: u8, body: &[u8]) -> Result<()> {
    let key = random::<4>()?;
    let mut frame = vec![0x80 | opcode];
    if body.len() < 126 {
        frame.push(0x80 | body.len() as u8)
    } else {
        frame.push(0xfe);
        frame.extend_from_slice(
            &u16::try_from(body.len())
                .map_err(|_| "frame too large")?
                .to_be_bytes(),
        )
    }
    frame.extend_from_slice(&key);
    frame.extend(body.iter().enumerate().map(|(i, b)| b ^ key[i % 4]));
    api.io.get_mut().write_all(&frame)?;
    api.io.get_mut().flush()?;
    Ok(())
}
fn receive(api: &mut Api, console: bool) -> Result<bool> {
    let mut h = [0; 2];
    api.io.read_exact(&mut h)?;
    if h[0] & 0xf0 != 0x80 || h[1] & 0x80 != 0 {
        return Err("invalid server frame".into());
    }
    let op = h[0] & 15;
    let n = match h[1] {
        126 => {
            api.io.read_exact(&mut h)?;
            u16::from_be_bytes(h) as u64
        }
        127 => {
            let mut b = [0; 8];
            api.io.read_exact(&mut b)?;
            u64::from_be_bytes(b)
        }
        n => n as u64,
    };
    if n > api::REPLY.bytes as u64 || op >= 8 && n > 125 {
        return Err("excessive frame size".into());
    }
    let mut data = vec![0; n as usize];
    api.io.read_exact(&mut data)?;
    match op {
        8 => return Ok(false),
        9 => send(api, 10, &data)?,
        10 => {}
        1 => {
            let msg = parse(&data, &api::REPLY)?;
            let mut out = io::stdout().lock();
            if !console {
                writeln!(out, "{}", msg.json())?
            } else if msg.get("refused").is_some() || msg.get("error").is_some() {
                return Err(Error(1, msg.json()));
            } else {
                out.write_all(msg.at("data").text("text").as_bytes())?
            }
            out.flush()?;
        }
        _ => return Err("unexpected WebSocket opcode".into()),
    }
    Ok(true)
}
pub fn run(
    api: &mut Api,
    query: &str,
    console: bool,
    timeout: Duration,
    duration: Option<Duration>,
) -> Result<()> {
    let key = Base64::encode_string(&random::<16>()?);
    let req=format!("GET /v1/stream{query} HTTP/1.1\r\nHost: {}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: {key}\r\nSec-WebSocket-Version: 13\r\n\r\n",api.authority);
    let h = api.head(req.as_bytes())?;
    if h.status != 101
        || h.accept.as_deref().map(str::as_bytes)
            != web::ws::accept_key(key.as_bytes())
                .as_ref()
                .map(|v| v.as_slice())
    {
        return Err(format!("WebSocket upgrade refused ({})", h.status).into());
    }
    let _guard = if console { Terminal::raw()? } else { None };
    let started = Instant::now();
    loop {
        let wait = duration.map_or(Duration::from_secs(1), |d| {
            d.saturating_sub(started.elapsed())
                .min(Duration::from_secs(1))
        });
        if wait.is_zero() {
            break;
        }
        api.io.get_mut().sock.until = Instant::now() + timeout;
        let pending = !api.io.buffer().is_empty()
            || api
                .io
                .get_mut()
                .conn
                .process_new_packets()
                .map_err(|e| e.to_string())?
                .plaintext_bytes_to_read()
                > 0;
        let mut fds = [
            libc::pollfd {
                fd: api.io.get_ref().sock.tcp.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: if console { 0 } else { -1 },
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        // SAFETY: the array has exactly two initialized entries, borrowed
        // exclusively while poll writes their revents.
        if unsafe {
            libc::poll(
                fds.as_mut_ptr(),
                2,
                if pending { 0 } else { wait.as_millis() as i32 },
            )
        } < 0
        {
            let e = io::Error::last_os_error();
            if e.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(e.into());
        }
        if fds[1].revents != 0 {
            let mut buf = [0; 1024];
            let n = io::stdin().read(&mut buf)?;
            let input = &buf[..n];
            let end = input.iter().position(|b| *b == 0x1d).unwrap_or(n);
            if end > 0 {
                send(api, 1, String::from_utf8_lossy(&input[..end]).as_bytes())?
            }
            if n == 0 || end < n {
                break;
            }
        }
        if (pending || fds[0].revents != 0) && !receive(api, console)? {
            break;
        }
    }
    let _ = send(api, 8, &1000u16.to_be_bytes());
    Ok(())
}
