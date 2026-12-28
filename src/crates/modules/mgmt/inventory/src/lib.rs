#![no_std]
//! Operator settings and pinned host addresses shared by setup and ssh.

extern crate alloc;

use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use core::fmt::Write;
use core::net::{Ipv4Addr, SocketAddrV4};
use kcore::{error::Error, fs};

pub mod config;
pub mod policy;
pub mod client;

type Outcome<T> = Result<T, String>;

pub const HOSTS: &str = "/etc/setup/hosts";

pub fn split(line: &str) -> (&str, &str) {
    let line = line.trim();
    line.split_once(char::is_whitespace).map(|(a, b)| (a, b.trim_start())).unwrap_or((line, ""))
}

pub fn read(path: &str) -> Outcome<String> {
    let data = fs::read(path, 32768).map_err(|e| format!("{}: {}", path, e))?;
    String::from_utf8(data).map_err(|_| format!("{}: invalid UTF-8", path).into())
}

pub fn name(s: &str) -> bool {
    !s.is_empty() && s.len() <= 63 && s.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

pub fn pin(s: &str) -> bool {
    s.strip_prefix("SHA256:")
        .is_some_and(|p| p.len() == 43 && p.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/')))
}

pub fn endpoint(s: &str) -> Outcome<SocketAddrV4> {
    s.parse::<Ipv4Addr>()
        .map(|ip| SocketAddrV4::new(ip, 22))
        .or_else(|_| s.parse())
        .map_err(|_| format!("invalid SSH endpoint {}", s).into())
}

#[derive(Clone)]
pub struct Node {
    pub name: String,
    pub nic: String,
    pub ip: Ipv4Addr,
    pub target: Option<(SocketAddrV4, String)>,
    pub disks: Vec<String>,
    pub mode: String,
    pub resolved: Option<String>,
    pub via: Option<String>,
}

pub fn legacy() -> Outcome<Vec<Node>> {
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
        let host = words.next().filter(|s| name(s) && *s != "local").ok_or_else(bad)?;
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

impl Node {
    pub fn command<'a>(&self, line: &'a str) -> alloc::borrow::Cow<'a, str> {
        match &self.target {
            None => alloc::borrow::Cow::Borrowed(line),
            Some((addr, key)) => alloc::borrow::Cow::Owned(client::pinned(self.via.as_deref().unwrap_or(""), *addr, key, line)),
        }
    }
}

/// Check all addresses first. Once every host accepts the plan, apply
/// pending assignments and collect the actual leases for invitations.
pub fn addresses<E: From<String> + From<&'static str>>(
    nodes: &mut [Node], mut changes: Option<&mut Vec<(usize, u64)>>, preview: bool,
    mut run: impl FnMut(&Node, &str) -> Result<String, E>, mut show: impl FnMut(&[u8]),
) -> Result<(), E> {
    let apply = changes.is_some();
    for i in 0..nodes.len() {
        let n = &nodes[i];
        let command = format!("net private {} {}{}", n.nic, n.mode, if apply { " stage" } else { "" });
        let result = run(n, &command)?;
        let (addr, status) = split(result.trim());
        let (state, ticket) = split(status);
        if !ticket.is_empty() {
            let ticket = ticket.parse::<u64>().map_err(|_| format!("{}: invalid network ticket", n.name))?;
            changes.as_mut().ok_or("unexpected network change")?.push((i, ticket));
        }
        if !matches!(state, "pending" | "ready") { return Err(format!("{}: {}", n.name, result).into()); }
        if preview || apply {
            show(format!("[{}] {} {} -> {} {}\n", n.name, n.nic, n.mode, addr, state).as_bytes());
        }
        if state == "pending" && !preview { return Err(format!("{}: address pending, run setup apply", n.name).into()); }
        if addr != "dhcp" {
            let ip = config::cidr(addr)?.0;
            if !n.ip.is_unspecified() && ip != n.ip { return Err(format!("{}: expected {}, got {}", n.name, n.ip, addr).into()); }
            nodes[i].ip = ip;
            nodes[i].resolved = Some(addr.into());
        }
    }
    Ok(config::unique(nodes)?)
}
