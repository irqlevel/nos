//! RDB access for trusted NOS modules. Only discovery fans out. An operation
//! is sent once to the confirmed replica, which still performs its own
//! quorum read and UUID check. A timeout after a write is indeterminate.
#![no_std]
#![forbid(unsafe_code)]

extern crate alloc;

use alloc::{format, string::String, vec::Vec};
use codec::{Reader, Writer as Frame};
use kcore::{error::Error, ipc::{self, Limits as Queue, Mailbox, Message, Scope}, mgmt::{self, Status, Writer},
            task, time::{boot_time_ns, Duration}};
use mgmtwire::{Limits, Value};

const MAIL: &str = "rdb.rpc.v1";
const DISCOVER: u32 = 0x5201;
const CALL: u32 = 0x5202;
const FOUND: u32 = 0x5203;
const ANSWER: u32 = 0x5204;
const MAX: usize = 256 * 1024;
const JSON: Limits = Limits { bytes: MAX, values: 32768, ..Limits::PARAMS };

pub fn text<'a>(v: &'a Value, key: &str) -> Result<&'a str, String> {
    v.get(key).and_then(Value::as_str).ok_or_else(|| format!("missing {}", key))
}

pub fn number(v: &Value, key: &str) -> Result<u64, String> {
    v.get(key).and_then(Value::as_u64).ok_or_else(|| format!("missing {}", key))
}

pub fn object(write: impl FnOnce(&mut Writer)) -> Result<Vec<u8>, String> {
    let mut body = Vec::new();
    let mut sink = |b: &[u8]| {
        if b.len() > Limits::PARAMS.bytes - body.len() || body.try_reserve(b.len()).is_err() { return false; }
        body.extend_from_slice(b);
        true
    };
    let mut w = Writer::new(&mut sink);
    w.begin_object();
    write(&mut w);
    w.end_object();
    if !w.ok() { return Err(String::from("invalid or oversized request")); }
    Ok(body)
}

fn invoke(provider: &str, method: &str, body: &[u8]) -> (Status, Vec<u8>) {
    let mut reply = Vec::new();
    let status = mgmt::call(provider, method, body, MAX, &mut |b| {
        if b.len() > MAX - reply.len() || reply.try_reserve(b.len()).is_err() { return false; }
        reply.extend_from_slice(b);
        true
    });
    (status, reply)
}

fn decode(status: Status, data: &[u8]) -> Result<Value, String> {
    let v = mgmtwire::json::parse(data, &JSON);
    if status != Status::Ok {
        return Err(String::from(v.as_ref().ok().and_then(|v| v.get("error"))
            .and_then(|e| e.get("message")).and_then(Value::as_str).unwrap_or(status.name())));
    }
    v.map_err(|_| String::from("invalid provider reply"))
}

pub fn local(provider: &str, method: &str, write: impl FnOnce(&mut Writer)) -> Result<Value, String> {
    let (status, data) = invoke(provider, method, &object(write)?);
    decode(status, &data).map_err(|why| format!("{}.{}: {}", provider, method, why))
}

pub struct Registry {
    pub id: [u8; 16],
    pub name: String,
    pub node: u64,
    pub hosts: Vec<(String, u64)>,
}

impl Registry {
    pub fn read() -> Result<Self, String> {
        let me = local("cluster", "status", |_| {})?;
        let view = local("cluster", "inventory", |_| {})?;
        let cluster = text(&me, "cluster_id")?;
        let name = text(me.get("this_host").ok_or("missing IPC identity")?, "name")?;
        let node = number(&me, "node")?;
        if view.get("confirmed").and_then(Value::as_bool) != Some(true)
            || text(&view, "cluster_id")? != cluster || node == 0 {
            return Err(String::from("registry identity unavailable"));
        }
        let mut hosts = Vec::new();
        for row in view.get("hosts").and_then(Value::as_list).ok_or("no registry hosts")? {
            let host = text(row, "name")?;
            if !members::valid_name(host) { return Err(String::from("invalid registry host")); }
            if matches!(text(row, "vote")?, "voter" | "learner") {
                hosts.push((String::from(host), number(row, "node")?));
            }
        }
        if !hosts.iter().any(|(h, n)| h == name && *n == node) { return Err(String::from("not an active registry member")); }
        Ok(Self { id: codec::unhex(cluster).ok_or("invalid cluster UUID")?, name: String::from(name), node, hosts })
    }

    pub fn contains(&self, host: &str, node: u64) -> bool {
        self.hosts.iter().any(|(h, n)| h == host && *n == node)
    }
}

fn status(name: &str, id: &str, host: &str) -> Result<u64, String> {
    let v = local("rdb", "status", |w| w.field_str("name", name))?;
    let member = number(&v, "member")?;
    if v.get("confirmed").and_then(Value::as_bool) != Some(true) || text(&v,"group_id")? != id
        || text(&v,"name")? != name || !v.get("hosts").and_then(Value::as_list).is_some_and(|rows|
            rows.iter().any(|r| text(r,"host").ok() == Some(host) && number(r,"member").ok() == Some(member))) {
        return Err(String::from("different or inactive RDB member"));
    }
    Ok(member)
}

/// Use a fresh mailbox per exchange. A late reply cannot reach the next call.
fn mailbox() -> Result<Mailbox, String> {
    Mailbox::new(Queue { messages: 32, bytes: 2 * MAX }).map_err(|e| String::from(e.name()))
}

fn until(mb: &Mailbox, end: u64) -> Option<Message> {
    while !task::stopping() {
        let left = end.saturating_sub(boot_time_ns());
        if left == 0 { break; }
        if let Some(m) = mb.recv(Duration::from_nanos(left.min(100_000_000))) { return Some(m); }
    }
    None
}

pub struct Database {
    pub registry: Registry,
    pub host: String,
    pub member: u64,
    node: u64,
    name: String,
    group: String,
}

impl Database {
    pub fn open(name: &str, group: &str) -> Result<Self, String> {
        if name.len() > 32 || !members::valid_name(name) { return Err(String::from("bad database name")); }
        let uuid = codec::unhex::<16>(group).ok_or("invalid database UUID")?;
        let registry = Registry::read()?;
        let mut db = Self { host: registry.name.clone(), node: registry.node, registry,
                            member: 0, name: String::from(name), group: codec::hex(&uuid) };
        if let Ok(member) = status(name, group, &db.host) {
            db.member = member;
            return Ok(db);
        }
        let mb = mailbox()?;
        let reference = mb.next_reference();
        let mut sent = 0;
        for (host, node) in &db.registry.hosts {
            if host == &db.host { continue; }
            let frame = db.frame(*node);
            if mb.send_to(&format!("{}@{}", MAIL, host), DISCOVER, reference, &frame.buf).is_ok() { sent += 1; }
        }
        let end = boot_time_ns() + 4_000_000_000;
        while sent > 0 {
            let Some(m) = until(&mb, end) else { break };
            if m.tag != FOUND || m.reference != reference { continue; }
            let Some(host) = ipc::peer_name(m.from) else { continue };
            let mut r = Reader::new(&m.data);
            if r.fixed() != Some(db.registry.id) || r.fixed() != Some(uuid) { continue; }
            let (Some(node), Some(member)) = (r.u64(), r.u64()) else { continue };
            if !r.done() || !db.registry.contains(&host, node) { continue; }
            if member == 0 { sent -= 1; continue; }
            db.host = host;
            db.node = node;
            db.member = member;
            return Ok(db);
        }
        Err(String::from("no confirmed replica for pinned database"))
    }

    fn frame(&self, to: u64) -> Frame {
        let mut w = Frame::new();
        w.fixed(&self.registry.id);
        w.u64(self.registry.node);
        w.u64(to);
        w.str(&self.name);
        w.str(&self.group);
        w
    }

    pub fn request(&self, method: &str, write: impl FnOnce(&mut Writer)) -> Result<Value, String> {
        let body = object(|w| {
            w.field_str("name", &self.name);
            w.field_str("group_id", &self.group);
            write(w);
        })?;
        validate(&self.registry.name, &self.name, &self.group, method, &body)?;
        if self.host == self.registry.name {
            let (status, data) = invoke("rdb", method, &body);
            return decode(status, &data);
        }
        let mut w = self.frame(self.node);
        w.u64(self.member);
        w.str(method);
        w.fixed(&body);
        let mb = mailbox()?;
        let reference = mb.next_reference();
        mb.send_to(&format!("{}@{}", MAIL, self.host), CALL, reference, &w.buf)
            .map_err(|e| format!("RDB request not sent: {}", e.name()))?;
        let end = boot_time_ns() + 12_000_000_000;
        while let Some(m) = until(&mb, end) {
            if m.tag != ANSWER || m.reference != reference || ipc::peer_name(m.from).as_deref() != Some(&self.host) {
                continue;
            }
            let mut r = Reader::new(&m.data);
            if r.u64() != Some(self.node) || r.u64() != Some(self.member) { continue; }
            let code = r.u32().ok_or("invalid RDB reply")?;
            return decode(Status::from_code(code as i32), r.bytes(r.remaining()).ok_or("short RDB reply")?);
        }
        Err(String::from("RDB response lost, check committed state before retrying"))
    }

    pub fn get(&self, key: &str) -> Result<Option<Value>, String> {
        let v = self.request("get", |w| w.field_str("key", key))?;
        match v.get("entries").and_then(Value::as_list) {
            Some([]) => Ok(None),
            Some([e]) if text(e,"key")? == key => Ok(Some(e.clone())),
            _ => Err(String::from("invalid RDB key response")),
        }
    }
}

// This is a typed service for trusted kernel peers, never a generic
// management proxy. Administrative actions and membership remain local.
fn validate(sender: &str, name: &str, group: &str, method: &str, body: &[u8]) -> Result<(), String> {
    let v = mgmtwire::json::parse(body, &Limits::PARAMS).map_err(|_| "invalid RDB request")?;
    if text(&v,"name")? != name || text(&v,"group_id")? != group { return Err(String::from("wrong database")); }
    match method {
        "get" | "scan" | "watch" | "txn" | "put" | "delete" => Ok(()),
        "placement" if name == "control" && text(&v,"host")? == sender &&
            matches!(text(&v,"action")?, "permit" | "bound" | "unbound" | "quiesce" | "settle") => Ok(()),
        _ => Err(String::from("unsupported peer operation")),
    }
}

pub struct Service(task::TaskHandle);
impl Drop for Service {
    fn drop(&mut self) { self.0.request_stop(); }
}

pub fn serve() -> kcore::error::Result<Service> {
    let mb = mailbox().map_err(|_| Error::NoMemory)?;
    mb.register(MAIL, Scope::Cluster).map_err(|_| Error::Busy)?;
    task::spawn_with("rdb/client", mb, run).map(Service).ok_or(Error::NoMemory)
}

fn run(mb: Mailbox) {
    while !task::stopping() {
        if let Some(m) = mb.recv(Duration::from_millis(100)) { let _ = handle(&mb, &m); }
    }
}

fn handle(mb: &Mailbox, msg: &Message) -> Option<()> {
    if !matches!(msg.tag, CALL | DISCOVER) || msg.data.len() > Limits::PARAMS.bytes + 160 { return None; }
    let sender = ipc::peer_name(msg.from)?;
    let mut r = Reader::new(&msg.data);
    let cluster = r.fixed::<16>()?;
    let from = r.u64()?;
    let to = r.u64()?;
    let name = r.str(32)?;
    let group = r.str(32)?;
    let uuid = codec::unhex::<16>(group)?;
    let reg = Registry::read().ok()?;
    if reg.id != cluster || to != reg.node || !reg.contains(&sender, from) { return None; }
    let mut w = Frame::new();
    if msg.tag == DISCOVER {
        if !r.done() { return None; }
        w.fixed(&cluster);
        w.fixed(&uuid);
        w.u64(to);
        w.u64(status(name, group, &reg.name).unwrap_or(0));
        mb.reply(msg, FOUND, &w.buf).ok()?;
    } else {
        let member = r.u64()?;
        let method = r.str(16)?;
        let body = r.bytes(r.remaining())?;
        let (result, data) = if validate(&sender, name, group, method, body).is_err() {
            (Status::Invalid, Vec::new())
        } else if status(name, group, &reg.name).ok() != Some(member) {
            (Status::Conflict, Vec::new())
        } else { invoke("rdb", method, body) };
        w.u64(to);
        w.u64(member);
        w.u32(result.code() as u32);
        w.fixed(&data);
        mb.reply(msg, ANSWER, &w.buf).ok()?;
    }
    Some(())
}
