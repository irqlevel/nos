//! /etc/api/api.toml: where the API listens and whom it takes, in the strict
//! TOML `conf` reads.
//!
//!     port = 39234
//!     listen = ["hv0", "eth0"]
//!     allow_eth0 = ["203.0.113.0/24", "198.51.100.7"]
//!     max_connections = 12
//!
//! `listen` names the interfaces -- hv0, the guests' switch, alone unless
//! told -- and `allow_<interface>` the networks a connection on it may come
//! from: none said, any. A client still has to show a key the API was given
//! (`clients`); the allowlist is what keeps everyone else from even its
//! handshake. Every key is optional; a key the file does not have, or one
//! given twice, is refused with its line. The allowlists are read again by
//! `api reload`; the rest is taken as the API starts. `api panel create`
//! adds the panel's VM to `allow_hv0` (`allowing`), every other line left as
//! it was.

use alloc::string::{String, ToString};
use alloc::vec::Vec;
use conf::{error, Value};
use web::cidr::Cidr;

/// The API's own port: the panel's relay is the host's 39233.
pub const DEFAULT_PORT: u16 = 39234;
/// The guests' switch, where the panel's VM is.
pub const DEFAULT_LISTEN: &str = "hv0";

/// Connections at once, in all; of one client's key; and in their
/// handshake. Each is a task and two of the kernel's 192 TCP slots, and a
/// handshake costs a signature and two checks of one. A key's eight are
/// the panel's: its stream, two for its requests, a stream a VM's console
/// open -- one however many of its tabs show it -- and one for a stream
/// being made again; at four, a second console was reset past them, the
/// panel's terminal saying `read ECONNRESET` (2026-11-15). Twelve in all
/// leave four for another client beside the panel at its most, 24 slots.
pub const DEFAULT_MAX_CONNECTIONS: u64 = 12;
pub const DEFAULT_MAX_PER_KEY: u64 = 8;
pub const DEFAULT_MAX_HANDSHAKES: u64 = 2;
/// What the file may raise them to.
pub const LIMIT_MAX: u64 = 32;
/// A connection that says nothing for this long is let go.
pub const DEFAULT_IDLE_SECS: u64 = 60;
pub const IDLE_SECS_MAX: u64 = 3600;
/// Interfaces listened on, and networks one allows, at most.
const LISTEN_MAX: usize = 4;
const ALLOW_MAX: usize = 64;
/// The most api.toml may be.
pub const MAX_BYTES: usize = 16 * 1024;
/// An interface's name, as `net` names them.
const NIC_NAME_MAX: usize = 15;

/// Each interface's allowlist, for those that have one.
pub type Allow = Vec<(String, Vec<Cidr>)>;

pub struct Config {
    pub port: u16,
    pub listen: Vec<String>,
    pub allow: Allow,
    pub max_connections: usize,
    pub max_per_key: usize,
    pub max_handshakes: usize,
    pub idle_secs: u64,
}

impl Config {
    pub fn defaults() -> Config {
        Config {
            port: DEFAULT_PORT,
            listen: alloc::vec![DEFAULT_LISTEN.to_string()],
            allow: Vec::new(),
            max_connections: DEFAULT_MAX_CONNECTIONS as usize,
            max_per_key: DEFAULT_MAX_PER_KEY as usize,
            max_handshakes: DEFAULT_MAX_HANDSHAKES as usize,
            idle_secs: DEFAULT_IDLE_SECS,
        }
    }

    /// Whether `other` would start the same server: its port, its
    /// interfaces and its limits -- what `api reload` cannot change.
    pub fn same_server(&self, other: &Config) -> bool {
        self.port == other.port && self.listen == other.listen && self.max_connections == other.max_connections
            && self.max_per_key == other.max_per_key && self.max_handshakes == other.max_handshakes
            && self.idle_secs == other.idle_secs
    }
}

/// Whether a connection on `nic` from `ip` may be taken: its interface's
/// allowlist has it, or the interface has none.
pub fn allows(allow: &Allow, nic: &str, ip: u32) -> bool {
    match allow.iter().find(|(n, _)| n == nic) {
        Some((_, nets)) => nets.iter().any(|c| c.contains(ip)),
        None => true,
    }
}

fn nic_name(name: &str) -> bool {
    !name.is_empty() && name.len() <= NIC_NAME_MAX && name.bytes().all(|b| b.is_ascii_alphanumeric())
}

/// An address or a network: `a.b.c.d` alone is that address.
pub fn network(text: &str) -> Option<Cidr> {
    Cidr::parse(text)
}

struct Reader {
    c: Config,
    /// Each allowlist as the file writes it: what `allowing` writes back.
    texts: Vec<(String, Vec<String>)>,
}

const KEYS: [&str; 6] = ["port", "listen", "max_connections", "max_per_key", "max_handshakes", "idle_secs"];

impl conf::Keys for Reader {
    fn known(&mut self, line: usize, key: &str) -> Result<(), String> {
        match key.strip_prefix("allow_") {
            Some(nic) if nic_name(nic) => Ok(()),
            _ if KEYS.contains(&key) => Ok(()),
            _ => Err(error(line, &alloc::format!("\"{}\" is not a key api.toml has", key))),
        }
    }

    fn assign(&mut self, line: usize, key: &str, value: Value) -> Result<(), String> {
        let c = &mut self.c;
        let count = |v: &Value, max: u64| match v {
            Value::Int(n) if (1..=max).contains(n) => Ok(*n),
            _ => Err(error(line, &alloc::format!("{} is a number from 1 to {}", key, max))),
        };
        match key {
            "port" => c.port = u16::try_from(count(&value, u64::from(u16::MAX))?).unwrap_or(DEFAULT_PORT),
            "max_connections" => c.max_connections = count(&value, LIMIT_MAX)? as usize,
            "max_per_key" => c.max_per_key = count(&value, LIMIT_MAX)? as usize,
            "max_handshakes" => c.max_handshakes = count(&value, LIMIT_MAX)? as usize,
            "idle_secs" => c.idle_secs = count(&value, IDLE_SECS_MAX)?,
            "listen" => {
                let Value::List(names) = value else {
                    return Err(error(line, "listen is a list of interfaces: [\"hv0\", \"eth0\"]"));
                };
                if names.is_empty() || names.len() > LISTEN_MAX {
                    return Err(error(line, &alloc::format!("listen names 1 to {} interfaces", LISTEN_MAX)));
                }
                for (i, n) in names.iter().enumerate() {
                    if !nic_name(n) || names[..i].contains(n) {
                        return Err(error(line, &alloc::format!("\"{}\" is not an interface's name, or is given twice", n)));
                    }
                }
                c.listen = names;
            }
            _ => {
                /* allow_<interface>, which `known` let through */
                let nic = key.strip_prefix("allow_").unwrap_or(key);
                let Value::List(texts) = value else {
                    return Err(error(line, &alloc::format!("{} is a list of networks: [\"10.0.100.0/24\"]", key)));
                };
                if texts.len() > ALLOW_MAX {
                    return Err(error(line, &alloc::format!("{} has more than {} networks", key, ALLOW_MAX)));
                }
                let mut nets = Vec::new();
                nets.try_reserve_exact(texts.len()).map_err(|_| String::from("out of memory"))?;
                for t in &texts {
                    nets.push(network(t).ok_or_else(|| error(line, &alloc::format!("\"{}\" is not an address or a network", t)))?);
                }
                c.allow.try_reserve(1).map_err(|_| String::from("out of memory"))?;
                c.allow.push((nic.to_string(), nets));
                self.texts.try_reserve(1).map_err(|_| String::from("out of memory"))?;
                self.texts.push((nic.to_string(), texts));
            }
        }
        Ok(())
    }
}

/// api.toml's text read; what is not said is its default.
pub fn parse(text: &str) -> Result<Config, String> {
    let mut reader = Reader { c: Config::defaults(), texts: Vec::new() };
    conf::parse(text, "api.toml", &mut reader)?;
    Ok(reader.c)
}

/// api.toml's text with `nic` among the interfaces listened on: its `listen`
/// with it added, every other line as it was. None where it is there already.
pub fn listening(text: &str, nic: &str) -> Result<Option<String>, String> {
    if !nic_name(nic) {
        return Err(alloc::format!("{} is not an interface's name", nic));
    }
    let config = parse(text)?;
    if config.listen.iter().any(|n| n == nic) {
        return Ok(None);
    }
    if config.listen.len() == LISTEN_MAX {
        return Err(alloc::format!("listen has {} interfaces, all there may be", LISTEN_MAX));
    }
    let mut names = config.listen.clone();
    names.push(nic.to_string());
    let mut line = String::from("listen = [");
    for (i, name) in names.iter().enumerate() {
        if i > 0 {
            line.push_str(", ");
        }
        conf::quoted(&mut line, name);
    }
    line.push_str("]\n");
    let mut reader = Reader { c: Config::defaults(), texts: Vec::new() };
    conf::edit(text, "api.toml", &mut reader, &[conf::Edit { key: "listen", line: Some(line) }]).map(Some)
}

/// api.toml's text with the address `ip` let in on `nic`: its
/// `allow_<nic>` with the address added -- or made, with it alone, where the
/// file has none, which lets nothing else in on `nic` from then on -- and
/// every other line as it was. None where the allowlist has it already.
pub fn allowing(text: &str, nic: &str, ip: u32) -> Result<Option<String>, String> {
    let mut reader = Reader { c: Config::defaults(), texts: Vec::new() };
    conf::parse(text, "api.toml", &mut reader)?;
    let mut texts = match reader.texts.iter().position(|(n, _)| n == nic) {
        Some(_) if allows(&reader.c.allow, nic, ip) => return Ok(None),
        Some(i) => core::mem::take(&mut reader.texts[i].1),
        None => Vec::new(),
    };
    if texts.len() >= ALLOW_MAX {
        return Err(alloc::format!("allow_{} has {} networks, all there may be", nic, ALLOW_MAX));
    }
    texts.push(alloc::format!("{}", super::http::Ip(ip)));
    let key = alloc::format!("allow_{}", nic);
    let mut line = alloc::format!("{} = [", key);
    for (i, t) in texts.iter().enumerate() {
        if i > 0 {
            line.push_str(", ");
        }
        conf::quoted(&mut line, t);
    }
    line.push_str("]\n");
    let mut reader = Reader { c: Config::defaults(), texts: Vec::new() };
    conf::edit(text, "api.toml", &mut reader, &[conf::Edit { key: &key, line: Some(line) }]).map(Some)
}
