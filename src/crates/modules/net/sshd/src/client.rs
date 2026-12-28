//! The ssh shell command. Only the authenticated parent can supply an agent.
use super::*;
use core::net::SocketAddrV4;
use inventory::{client, split};
use kcore::task::stdio;

// The session owns the agent and both encrypted transports. A command
// worker may ask its own session to run a pinned command, never to sign
// arbitrary data. No locks are held over network operations.
struct Request {
    nic: String,
    addr: SocketAddrV4,
    key: String,
    command: String,
}

type Reply = Result<(u32, String), String>;

impl Request {
    fn execute(self, shared: &Shared, io: &mut dyn ssh::Io) -> Reply {
        if !io.forwarded() {
            return Err("connect with ssh -A first".into());
        }
        let nic = if self.nic.is_empty() { shared.management } else {
            Nic::find(&self.nic).ok_or("no such SSH interface")?
        };
        let addr = self.addr;
        // A burst of loop iterations can hit TCP's slot reclamation before
        // the sweep has released a closing connection. Retry a fast failure
        // once, before the handshake. Never replay a remote command.
        let start = boot_time_ns();
        let connect = || TcpStream::connect(&nic, u32::from(*addr.ip()), addr.port());
        let stream = connect().or_else(|| {
            if boot_time_ns().saturating_sub(start) < NS_PER_SEC && io.idle(POLL_MS)
                && !shared.stop.load(Ordering::Acquire)
            {
                connect()
            } else {
                None
            }
        }).ok_or_else(|| format!("cannot connect to {}", addr))?;
        let mut link = KernelLink { stream, shared };
        if self.key.is_empty() && self.command.is_empty() {
            return io.probe(&mut link).map(|key| (0, key)).map_err(|e| format!("{}: {}", addr, e));
        }
        let (status, data) =
            io.exec(&mut link, &self.key, "root", &self.command).map_err(|e| format!("{}: {}", addr, e))?;
        let output =
            String::from_utf8_lossy(&data).chars().filter(|&c| !c.is_control() || matches!(c, '\n' | '\t')).collect();
        Ok((status, output))
    }
}

pub(super) fn register() -> kcore::error::Result<Command> {
    Command::register("ssh", client::HELP, |args, out| {
        if let Err((code, message)) = run(args, out) {
            out.write_error(format!("ssh: failed (exit {}): {}\n", code, message).as_bytes());
            out.set_status(code);
        }
    })
}

fn resolve(cmd: &client::Invocation<'_>) -> Result<Option<String>, String> {
    let hosts = if !cmd.named() { Vec::new() }
        else if inventory::config::exists("hosts")? { inventory::config::hosts()? }
        else { inventory::legacy()? };
    Ok(cmd.target(&hosts)?.map(|(nic, addr, key)| client::pinned(nic, addr, key, cmd.command)))
}

fn run(args: &str, out: &mut Output) -> Result<(), (u32, String)> {
    let cmd = client::parse(args).map_err(|e| (1, e))?;
    let Some(line) = resolve(&cmd).map_err(|e| (1, e))? else {
        let local = cmd.command;
        if matches!(split(local).0, "ssh" | "script" | "setup" | "rmmod") {
            return Err((1, "recursive command".into()));
        }
        let code = kcore::cmd::dispatch(local, &mut |data| out.write_bytes(data));
        out.set_status(code);
        return Ok(());
    };
    let mut buffer = alloc::vec![0; 128 * 1024];
    match stdio::request(line.as_bytes(), &mut buffer) {
        Some(Ok((0, n))) => { out.write_bytes(&buffer[..n]); Ok(()) }
        Some(Ok((code, n))) => Err((code, String::from_utf8_lossy(&buffer[..n]).trim().into())),
        Some(Err(0)) => Err((1, "SSH reply too long".into())),
        Some(Err(n)) => Err((1, String::from_utf8_lossy(&buffer[..n]).into_owned())),
        None => Err((1, "connect with ssh -A first".into())),
    }
}

/// Only a pinned command or a host-key probe. Never sign arbitrary bytes.
pub(super) fn serve(shared: &Shared, io: &mut dyn ssh::Io, data: &[u8], reply: &mut [u8]) -> Option<stdio::Reply> {
    let (verb, args) = split(core::str::from_utf8(data).ok()?);
    let req = match verb {
        "ssh" => {
            let cmd = client::parse(args).ok()?;
            let (nic, addr, key) = cmd.target(&[]).ok()??;
            Request { nic: nic.into(), addr, key: key.into(), command: cmd.command.into() }
        }
        "ssh-probe" => {
            let (addr, nic) = split(args);
            Request { nic: nic.into(), addr: addr.parse().ok()?, key: String::new(), command: String::new() }
        }
        _ => return None,
    };
    let result = req.execute(shared, io);
    let text = match &result { Ok((_, text)) | Err(text) => text };
    if text.len() > reply.len() { return Some(Err(0)); }
    reply[..text.len()].copy_from_slice(text.as_bytes());
    Some(match result { Ok((code, _)) => Ok((code, text.len())), Err(_) => Err(text.len()) })
}
