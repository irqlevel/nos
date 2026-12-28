//! Syntax and resolution shared by the shell command and its preflight.
use super::*;

pub const HELP: &str = "ssh <node> \"command\" | ssh [nic=eth0] root@<ip>[:port] SHA256:<pin> \"command\" (ssh -A)";

pub struct Invocation<'a> {
    pub dest: &'a str,
    pub command: &'a str,
    nic: &'a str,
    direct: Option<(SocketAddrV4, &'a str)>,
}

pub fn parse(args: &str) -> Outcome<Invocation<'_>> {
    let (first, rest) = split(args);
    let (nic, args) = match first.strip_prefix("nic=") {
        Some(n) if config::nic(n) => (n, rest),
        Some(_) => return Err(HELP.into()),
        None => ("", args),
    };
    let (dest, mut cmd) = split(args);
    if dest.contains('\x01') { return Err("expected fixed SSH host".into()); }
    let direct = if let Some(ip) = dest.strip_prefix("root@") {
        let (key, rest) = split(cmd);
        let addr = endpoint(ip)?;
        if !pin(key) || addr.port() == 0 || addr.ip().is_unspecified() { return Err(HELP.into()); }
        cmd = rest;
        Some((addr, key))
    } else {
        if !name(dest) { return Err(HELP.into()); }
        None
    };
    if let Some(quote @ ('"' | '\'')) = cmd.chars().next() {
        cmd = cmd[1..].strip_suffix(quote).filter(|s| !s.contains(quote)).ok_or(HELP)?.trim();
    }
    if cmd.is_empty() || cmd.starts_with(['"', '\'']) || cmd.contains(['\r', '\n', '\0']) { return Err(HELP.into()); }
    Ok(Invocation { dest, command: cmd, direct, nic })
}

pub fn pinned(nic: &str, addr: SocketAddrV4, key: &str, cmd: &str) -> String {
    let via = if nic.is_empty() { String::new() } else { format!("nic={} ", nic) };
    format!("ssh {}root@{} {} {}", via, addr, key, cmd)
}

impl Invocation<'_> {
    pub fn named(&self) -> bool { self.direct.is_none() && self.dest != "local" }

    /// Resolve once against the caller's checked snapshot. None denotes
    /// the coordinator, including an explicit local entry in hosts.toml.
    pub fn target<'a>(&'a self, nodes: &'a [Node]) -> Outcome<Option<(&'a str, SocketAddrV4, &'a str)>> {
        if let Some((addr, key)) = self.direct { return Ok(Some((self.nic, addr, key))); }
        if self.dest == "local" { return Ok(None); }
        let node = nodes.iter().find(|n| n.name == self.dest)
            .ok_or_else(|| format!("unknown host {}", self.dest))?;
        let Some((addr, key)) = &node.target else { return Ok(None); };
        let default = if *addr.ip() == node.ip { nodes[0].nic.as_str() } else { self.nic };
        Ok(Some((node.via.as_deref().unwrap_or(default), *addr, key)))
    }
}
