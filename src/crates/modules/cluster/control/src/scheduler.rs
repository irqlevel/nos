//! Fan out a sizing-only probe over the control lane. No image, VM
//! definition or credential is sent here. The selected owner still checks
//! disk and network and RDB compares the exact budget revision at commit.

use super::*;
use kcore::{ipc::{self, Limits as Queue, Mailbox, Scope}, time::{boot_time_ns, Duration}};
use rdbclient::Registry;

const NAME: &str = "control.capacity";
const ASK: u32 = 0x5310;
const RESPONSE: u32 = 0x5311;

fn mailbox() -> Result<Mailbox, Error> {
    Mailbox::new(Queue { messages: 64, bytes: 128 * 1024 }).map_err(|_| Error::NoMemory)
}

pub fn serve() -> Result<task::TaskHandle, Error> {
    let mb = mailbox()?;
    mb.register(NAME, Scope::Cluster).map_err(|_| Error::Busy)?;
    task::spawn_with("control/capacity", mb, serve_loop).ok_or(Error::NoMemory)
}

fn serve_loop(mb: Mailbox) {
    while !task::stopping() {
        let Some(m) = mb.recv(Duration::from_millis(100)) else { continue };
        if m.tag != ASK || m.data.len() > 512 { continue; }
        let Some(sender) = ipc::peer_name(m.from) else { continue };
        let Ok(q) = mgmtwire::json::parse(&m.data, &Limits::PARAMS) else { continue };
        let Ok(reg) = Registry::read() else { continue };
        if text(&q,"cluster").ok() != Some(&codec::hex(&reg.id))
            || !reg.contains(&sender, number(&q,"from").unwrap_or(0))
            || number(&q,"to").ok() != Some(reg.node) { continue; }
        let result = sample(&q, reg.node).unwrap_or_default();
        let _ = mb.reply(&m, RESPONSE, &result);
    }
}

fn sample(q: &Value, node: u64) -> Result<Vec<u8>, String> {
    let group = text(q,"group_id")?;
    let cpus = number(q,"cpus")?;
    let ram = number(q,"memory_mib")?;
    let c = local("vm", "capacity", |w| {
        w.field_str("budget_group", group);
        w.field_uint("cpus", cpus);
        w.field_uint("memory_mib", ram);
    })?;
    let fields = ["cpus","available_cpus","assigned_vcpus","resident_cpus","resident_mib",
                  "memory_bytes","free_bytes","required_bytes","required_cpus","vms_listed","vms_max"];
    let mut values = [0; 11];
    for (v,k) in values.iter_mut().zip(fields) { *v = number(&c,k)?; }
    object(|w| {
        w.field_uint("node", node);
        for (k,v) in fields.iter().zip(values) { w.field_uint(k,v); }
    })
}

pub fn rank(mut p: Params) -> Result<Vec<u8>, String> {
    let id = p.str("group_id", 32).map_err(|e| e.why)?;
    let cpus = p.uint("cpus", 1, 65535).map_err(|e| e.why)?;
    let ram = p.uint("memory_mib", 1, u64::MAX >> 20).map_err(|e| e.why)?;
    let policy = p.opt_str("policy", 6).map_err(|e| e.why)?.unwrap_or("spread");
    if !matches!(policy, "pack" | "spread") { return Err(String::from("unknown policy")); }
    p.finish().map_err(|e| e.why)?;
    let db = Database::open("control", id)?;
    let reg = &db.registry;
    let group = codec::hex(&reg.id);
    let held = db.request("scan", |w| w.field_str("prefix","capacity/"))?;
    let claims = db.request("scan", |w| w.field_str("prefix","reservations/node/"))?;
    if [&held, &claims].iter().any(|v| v.get("more").and_then(Value::as_bool) != Some(false)) {
        return Err(String::from("incomplete capacity inventory"));
    }
    let budgets = held.get("entries").and_then(Value::as_list).ok_or("missing capacity rows")?;
    let busy = claims.get("entries").and_then(Value::as_list).ok_or("missing reservations")?;
    let inventory = local("cluster","inventory", |_| {})?;
    let members = inventory.get("hosts").and_then(Value::as_list).ok_or("missing hosts")?;
    if text(&inventory, "cluster_id")? != group || inventory.get("confirmed").and_then(Value::as_bool) != Some(true) {
        return Err(String::from("stale registry"));
    }
    let mb = mailbox().map_err(|_| "no capacity mailbox")?;
    let reference = mb.next_reference();
    let mut outstanding = Vec::new();
    let mut samples = Vec::new();
    let mut probed = 0;
    for (host, node) in &reg.hosts {
        if !members.iter().any(|m| text(m,"name").ok() == Some(host) && number(m,"node").ok() == Some(*node)
            && m.get("maintenance").and_then(Value::as_bool) == Some(false)) { continue; }
        let k = format!("reservations/node/{}",host);
        if busy.iter().any(|v| text(v,"key").ok() == Some(&k)) { continue; }
        probed += 1;
        let q = object(|w| {
            w.field_str("cluster", &group);
            w.field_uint("from", reg.node);
            w.field_uint("to", *node);
            w.field_str("group_id", id);
            w.field_uint("cpus", cpus);
            w.field_uint("memory_mib", ram);
        })?;
        if *node == reg.node {
            if let Ok(data) = sample(&mgmtwire::json::parse(&q, &Limits::PARAMS).map_err(|_| "bad probe")?, *node) {
                samples.push((host, *node, data));
            }
        } else if mb.send_to(&format!("{}@{}",NAME,host), ASK, reference, &q).is_ok() {
            outstanding.push((host, *node));
        }
    }
    let end = boot_time_ns() + 2_000_000_000;
    while !outstanding.is_empty() && boot_time_ns() < end && !task::stopping() {
        let Some(m) = mb.recv(Duration::from_millis(100)) else { continue };
        if m.reference != reference || m.tag != RESPONSE { continue; }
        let Some(from) = ipc::peer_name(m.from) else { continue };
        let Some(at) = outstanding.iter().position(|(h,_)| **h == from) else { continue };
        let (h,id) = outstanding.swap_remove(at);
        if !m.data.is_empty() && m.data.len() <= 1024 { samples.push((h,id,m.data)); }
    }
    let mut fits = Vec::new();
    for (host,node,raw) in samples {
        let v = mgmtwire::json::parse(&raw,&Limits::PARAMS).map_err(|_| "invalid sample")?;
        if number(&v,"node")? != node || number(&v,"required_cpus")? != cpus
            || number(&v,"required_bytes")? != ram << 20 { continue; }
        let k = format!("capacity/{}", host);
        let budget = budgets.iter().find(|e| text(e,"key").ok() == Some(&k));
        let used = |field| budget.map_or(Ok(0),|e| number(e, field));
        let required = used("reserved_cpus")?;
        let reserved = used("reserved_mib")?;
        let total = number(&v,"cpus")?;
        let memory = number(&v,"memory_bytes")? >> 20;
        let cpu = number(&v,"available_cpus")?.saturating_sub(required.saturating_sub(number(&v,"resident_cpus")?))
            .min(total.saturating_sub(required));
        let free = (number(&v,"free_bytes")? >> 20).saturating_sub(reserved.saturating_sub(number(&v,"resident_mib")?))
            .min(memory.saturating_sub(reserved));
        if cpu < cpus || free < ram { continue; }
        let idle = total.saturating_sub(number(&v,"assigned_vcpus")?).saturating_sub(cpus);
        let after_cpu = (cpu-cpus).min(idle).saturating_mul(1_000_000) / total;
        let after_mem = (free-ram).saturating_mul(1_000_000) / memory;
        let score = (after_cpu.min(after_mem), after_cpu+after_mem);
        fits.push((score,host,raw,used("modified")?,required,reserved));
    }
    fits.sort_unstable_by(|a,b| {
        let ord = if policy == "spread" { b.0.cmp(&a.0) } else { a.0.cmp(&b.0) };
        ord.then(a.1.cmp(b.1))
    });
    object(|w| {
        w.field_str("cluster_id", &group);
        w.field_str("group_id", id);
        w.field_uint("probed", probed);
        w.field_uint("unanswered", outstanding.len() as u64);
        w.key("candidates");
        w.begin_list();
        for (_, host, raw, revision, cpu, mib) in fits {
            w.begin_object();
            w.field_str("host",host);
            w.field_uint("capacity_revision",revision);
            w.field_uint("reserved_cpus",cpu);
            w.field_uint("reserved_mib",mib);
            w.key("capacity");
            w.raw_value(&raw);
            w.end_object();
        }
        w.end_list();
    })
}
