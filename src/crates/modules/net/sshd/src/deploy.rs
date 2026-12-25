//! Deployment commands. Only KernelShell can lend us its own connection.
//! Console commands never look up a session by name, address or task id.
use super::*;
use core::net::{Ipv4Addr, SocketAddrV4};
use kcore::fs;

mod script;
mod steps;

type Outcome<T> = Result<T, String>;
const HOSTS: &str = "/etc/setup/hosts";
const SSH: &str = "ssh <node> <command> | ssh [nic=eth0] root@<ip>[:port] SHA256:<pin> <command> (login with ssh -A)";
const SCRIPT: &str = "script [--dry-run] <path> [args...]";
const SETUP: &str = "setup [--dry-run] cluster <name> | vnet <name> <subnet> | nbs <name> | disks confirm | panel";
const COMMANDS: &[(&str, &str)] = &[("ssh", SSH), ("script", SCRIPT), ("setup", SETUP)];

struct Console<'a>(&'a mut Output);
impl ssh::Io for Console<'_> {
    fn write(&mut self, data: &[u8]) {
        self.0.write_bytes(data);
    }
    fn read(&mut self, _: &mut [u8], _: u64) -> Option<usize> {
        None
    }
    fn idle(&mut self, _: u64) -> bool {
        true
    }
}

pub(super) fn register() -> kcore::error::Result<Vec<Command>> {
    COMMANDS
        .iter()
        .map(|&(name, help)| {
            Command::register(name, help, move |args, out| {
                run(None, name, args, &mut Console(out));
            })
        })
        .collect()
}

pub(super) fn handle(shared: &Shared, line: &str, io: &mut dyn ssh::Io) -> bool {
    let (name, args) = split(line);
    if !COMMANDS.iter().any(|&(n, _)| n == name) {
        return false;
    }
    run(Some(shared), name, args, io);
    true
}

struct Runner<'a> {
    shared: Option<&'a Shared>,
    io: &'a mut dyn ssh::Io,
}

fn run(shared: Option<&Shared>, name: &str, args: &str, io: &mut dyn ssh::Io) {
    let mut runner = Runner { shared, io };
    let result = match name {
        "ssh" => runner.ssh(args),
        "setup" if args.starts_with("step ") => steps::local(&args[5..]),
        _ => runner.script(name, args),
    };
    match result {
        Ok(text) => runner.io.write(text.as_bytes()),
        Err(problem) => {
            runner.io.set_status(1);
            runner.io.write(format!("{}: {}\n", name, problem).as_bytes());
        }
    }
}

fn split(line: &str) -> (&str, &str) {
    let line = line.trim();
    line.split_once(char::is_whitespace).map(|(a, b)| (a, b.trim_start())).unwrap_or((line, ""))
}

fn read(path: &str) -> Outcome<String> {
    let data = fs::read(path, 32768).map_err(|e| format!("{}: {}", path, e))?;
    String::from_utf8(data).map_err(|_| format!("{}: invalid UTF-8", path))
}

fn name(s: &str) -> bool {
    !s.is_empty() && s.len() <= 63 && s.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

fn pin(s: &str) -> bool {
    s.strip_prefix("SHA256:")
        .is_some_and(|p| p.len() == 43 && p.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/')))
}

fn endpoint(s: &str) -> Outcome<SocketAddrV4> {
    s.parse::<Ipv4Addr>()
        .map(|ip| SocketAddrV4::new(ip, 22))
        .or_else(|_| s.parse())
        .map_err(|_| format!("invalid SSH endpoint {}", s))
}

struct Node {
    name: String,
    nic: String,
    ip: Ipv4Addr,
    target: Option<(SocketAddrV4, String)>,
    disk: Option<String>,
}

fn inventory() -> Outcome<Vec<Node>> {
    let mut nodes: Vec<Node> = Vec::new();
    for (i, line) in read(HOSTS)?.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let bad = || {
            format!("{}:{}: expected NAME NIC IP local | NAME NIC IP SSH-IP[:port] SHA256:key, optional disk or partition ID", HOSTS,i+1)
        };
        let mut words = line.split_whitespace();
        let host = words.next().filter(|s| name(s)).ok_or_else(bad)?;
        let nic = words.next().filter(|s| name(s)).ok_or_else(bad)?;
        let ip: Ipv4Addr = words.next().and_then(|s| s.parse().ok()).ok_or_else(bad)?;
        let target = match words.next().ok_or_else(bad)? {
            "local" => None,
            addr => Some((endpoint(addr)?, words.next().filter(|s| pin(s)).ok_or_else(bad)?.into())),
        };
        let disk = words.next();
        if disk.is_some_and(|s| !steps::device(s))
            || words.next().is_some()
            || nodes.len() >= 16
            || nodes.is_empty() != target.is_none()
            || ip.is_unspecified()
            || nodes.iter().any(|n| {
                n.name == host
                    || n.ip == ip
                    || n.target.as_ref().zip(target.as_ref()).is_some_and(|(a, b)| a.0 == b.0 || a.1 == b.1)
            })
        {
            return Err(bad());
        }
        nodes.push(Node { name: host.into(), nic: nic.into(), ip, target, disk: disk.map(String::from) });
    }
    if nodes.is_empty() {
        return Err(format!("{}: local host first", HOSTS));
    }
    Ok(nodes)
}

impl Runner<'_> {
    fn remote(&mut self, nic: &str, addr: SocketAddrV4, key: &str, cmd: &str) -> Outcome<String> {
        if !self.io.forwarded() {
            return Err("connect with ssh -A first".into());
        }
        let shared = self.shared.ok_or("no SSH session")?;
        let nic = Nic::find(nic).ok_or("no such SSH interface")?;
        let stream = TcpStream::connect(&nic, u32::from(*addr.ip()), addr.port())
            .ok_or_else(|| format!("cannot connect to {}", addr))?;
        let mut link = KernelLink { stream, shared };
        let (status, data) = self.io.exec(&mut link, key, "root", cmd).map_err(|e| format!("{}: {}", addr, e))?;
        let output: String =
            String::from_utf8_lossy(&data).chars().filter(|&c| !c.is_control() || matches!(c, '\n' | '\t')).collect();
        if status != 0 {
            return Err(format!("{}: exit {}: {}", addr, status, output.trim()));
        }
        Ok(output)
    }

    fn ssh(&mut self, args: &str) -> Outcome<String> {
        let (first, rest) = split(args);
        let (nic, args) = first.strip_prefix("nic=").map_or(("eth0", args), |n| (n, rest));
        let (dest, cmd) = split(args);
        if cmd.is_empty() {
            return Err(SSH.into());
        }
        if let Some(ip) = dest.strip_prefix("root@") {
            let (key, cmd) = split(cmd);
            if !pin(key) || cmd.is_empty() {
                return Err(SSH.into());
            }
            return self.remote(nic, endpoint(ip)?, key, cmd);
        }
        let nodes = inventory()?;
        let n = nodes.iter().find(|n| n.name == dest).ok_or("unknown node")?;
        let (addr, key) = n.target.as_ref().ok_or("local host")?;
        self.remote(if *addr.ip() == n.ip { &nodes[0].nic } else { nic }, *addr, key, cmd)
    }
}
