//! Deployment commands. Only KernelShell can lend us its own connection.
//! Console commands never look up a session by name, address or task id.
use super::*;
use core::net::{Ipv4Addr, SocketAddrV4};
use kcore::fs;

mod config;
mod plan;
mod setup;
mod script;
mod source;
mod steps;
mod values;

type Outcome<T> = Result<T, Failure>;

struct Failure {
    code: u32,
    message: String,
    reported: bool,
    // Only a completed command or expectation can select an else arm.
    // A lost SSH session is a failure of the script itself.
    test_result: bool,
}

impl From<String> for Failure {
    fn from(message: String) -> Self {
        Self::new(1, message)
    }
}

impl From<&str> for Failure {
    fn from(message: &str) -> Self {
        String::from(message).into()
    }
}

impl Failure {
    fn new(code: u32, message: String) -> Self {
        Self { code, message, reported: false, test_result: false }
    }

    fn status(code: u32, message: String) -> Self {
        Self { test_result: true, ..Self::new(code, message) }
    }

    fn at(self, context: String) -> Self {
        Self { message: format!("{}: {}", context, self.message), ..self }
    }

    fn report(&mut self, runner: &mut Runner<'_>, name: &str) {
        if !self.reported {
            runner.write_error(&format!("{}: failed (exit {}): {}\n", name, self.code, self.message));
            self.reported = true;
        }
    }
}
const HOSTS: &str = "/etc/setup/hosts";
const SSH: &str = "ssh <node> <command> | ssh [nic=eth0] root@<ip>[:port] SHA256:<pin> <command> (ssh -A)";
const SCRIPT: &str = "script [--dry-run] <path> [args...]";
const SETUP: &str = "setup [init|host|hosts|ip|check|plan|apply|status|cluster|vnet|nbs|disks|panel|help]";
const COMMANDS: &[(&str, &str)] = &[("ssh", SSH), ("script", SCRIPT), ("setup", SETUP)];

// The session owns the agent and both encrypted transports. A command
// worker may ask its own session to run a pinned command, never to sign
// arbitrary data. No locks are held over network operations.
pub(super) struct Request {
    nic: String,
    addr: SocketAddrV4,
    key: String,
    command: String,
}

pub(super) type Reply = Result<(u32, String), String>;

impl Request {
    pub(super) fn execute(self, shared: &Shared, io: &mut dyn ssh::Io) -> Reply {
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

pub(super) fn register() -> kcore::error::Result<Vec<Command>> {
    COMMANDS
        .iter()
        .map(|&(name, help)| {
            Command::register(name, help, move |args, out| {
                let code = Runner::Console(out).run(name, args);
                out.set_status(code);
            })
        })
        .collect()
}

pub(super) fn handle(side: &mut CommandSide, line: &str) -> Option<u32> {
    let (name, args) = split(line);
    if !COMMANDS.iter().any(|&(n, _)| n == name) {
        return None;
    }
    Some(Runner::Session(side).run(name, args))
}

enum Runner<'a> {
    Console(&'a mut Output),
    Session(&'a mut CommandSide),
}

impl Runner<'_> {
    fn write(&mut self, data: &[u8]) {
        match self {
            Self::Console(out) => out.write_bytes(data),
            Self::Session(side) => kcore::cmd::Session::write(*side, data),
        }
    }

    fn write_error(&mut self, message: &str) {
        match self {
            Self::Console(out) => out.write_error(message.as_bytes()),
            Self::Session(side) => kcore::cmd::Session::write_error(*side, message.as_bytes()),
        }
    }

    fn closed(&self) -> bool {
        matches!(self, Self::Session(side) if side.disconnected())
    }

    fn run(&mut self, name: &str, args: &str) -> u32 {
        // The private RPC returns the command's diagnostic and SSH status.
        // Only the coordinator adds the step and exit code to stderr.
        let internal = name == "setup" && args.starts_with("step ");
        let result = match name {
            "ssh" => self.ssh(args),
            "setup" if internal => steps::local(&args[5..]),
            "setup" => self.setup(args),
            _ => self.script(name, args),
        };
        match result {
            Ok(text) => {
                self.write(text.as_bytes());
                0
            }
            Err(mut problem) => {
                if internal {
                    self.write_error(&format!("{}\n", problem.message));
                } else {
                    problem.report(self, name);
                }
                problem.code
            }
        }
    }
}

fn split(line: &str) -> (&str, &str) {
    let line = line.trim();
    line.split_once(char::is_whitespace).map(|(a, b)| (a, b.trim_start())).unwrap_or((line, ""))
}

fn read(path: &str) -> Outcome<String> {
    let data = fs::read(path, 32768).map_err(|e| format!("{}: {}", path, e))?;
    String::from_utf8(data).map_err(|_| format!("{}: invalid UTF-8", path).into())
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
        .map_err(|_| format!("invalid SSH endpoint {}", s).into())
}

#[derive(Clone)]
struct Node {
    name: String,
    nic: String,
    ip: Ipv4Addr,
    target: Option<(SocketAddrV4, String)>,
    disks: Vec<String>,
    mode: String,
    resolved: Option<String>,
    via: Option<String>,
}

fn inventory(files: &[source::File]) -> Outcome<Vec<Node>> {
    if config::exists("hosts")? { return config::nodes(files); }
    legacy()
}

fn legacy() -> Outcome<Vec<Node>> {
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
        if disk.is_some_and(|s| !config::device(s))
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
            return Err(bad().into());
        }
        nodes.push(Node { name: host.into(), nic: nic.into(), ip, target,
            disks: disk.into_iter().map(String::from).collect(), mode: String::from("auto"), resolved: None, via: None });
    }
    if nodes.is_empty() {
        return Err(format!("{}: local host first", HOSTS).into());
    }
    Ok(nodes)
}

impl Runner<'_> {
    fn remote(&mut self, nic: &str, addr: SocketAddrV4, key: &str, cmd: &str) -> Outcome<String> {
        let Self::Session(side) = self else { return Err("connect with ssh -A first".into()) };
        let (code, text) = side
            .request(Request { nic: nic.into(), addr, key: key.into(), command: cmd.into() })
            .ok_or("session closed")??;
        if code == 0 {
            return Ok(text);
        }
        Err(Failure::status(code, format!("{}: {}", addr, text.trim())))
    }

    fn ssh(&mut self, args: &str) -> Outcome<String> {
        let (first, rest) = split(args);
        let (nic, args) = first.strip_prefix("nic=").map_or(("", args), |n| (n, rest));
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
        let nodes = if config::exists("hosts")? { config::hosts()? } else { legacy()? };
        let n = nodes.iter().find(|n| n.name == dest).ok_or("unknown node")?;
        let (addr, key) = n.target.as_ref().ok_or("local host")?;
        self.remote(n.via.as_deref().unwrap_or(if *addr.ip() == n.ip { &nodes[0].nic } else { nic }), *addr, key, cmd)
    }
}
