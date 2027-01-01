//! Desired power and the single owner live in one revisioned decision.
//! A transition away from the original owner is irreversible. No local
//! clock, timeout or expired controller lease confers ownership.
use super::*;
use rdb::placement::{self, Resources};

fn spec(bytes: &[u8]) -> ResultOf<Value> {
    mgmtwire::json::parse(bytes, &Limits::PARAMS).map_err(|_| bad("invalid placement"))
}

fn field<'a>(v: &'a Value, k: &str) -> ResultOf<&'a str> {
    v.get(k).and_then(Value::as_str).ok_or_else(|| bad("missing placement field"))
}

fn number(v: &Value, k: &str) -> ResultOf<u64> {
    v.get(k).and_then(Value::as_u64).filter(|n| *n != 0).ok_or_else(|| bad("missing placement number"))
}

fn member(v: &Value, spare: bool) -> ResultOf<&str> {
    let name = field(v, if spare { "standby" } else { "host" })?;
    if !members::valid_name(name) { return Err(bad("invalid host")); }
    let id = number(v, if spare { "standby_id" } else { "node" })?;
    available(name, Some((field(v, "cluster")?, id)))?;
    Ok(name)
}

fn power(p: &mut Params, spare: bool) -> ResultOf<&'static str> {
    match (spare, p.str("power", 8)?) {
        (false, "running") => Ok("running"),
        (false, "stopped") => Ok("stopped"),
        (true, "running") => Ok("standby-running"),
        (true, "stopped") => Ok("standby-stopped"),
        _ => Err(bad("expected running or stopped")),
    }
}

fn counters(v: &Value) -> ResultOf<Resources> {
    Ok(Resources { cpus: number(v, "cpus")?, mib: number(v, "memory_mib")? })
}

/// The same idle disk cannot back two placements. Keep these indexes
/// through failures and handovers, until both copies confirm quiescence.
fn exclusive(tx: &mut Transaction, doc: &Value, reserve: bool) -> ResultOf<()> {
    if field(doc, "restart")? != "anywhere" { return Ok(()); }
    let owner = field(doc, "uuid")?.as_bytes();
    let mut claim = |key: String| {
        let k = key.into_bytes();
        if reserve {
            tx.compare.push(Compare::Modified(k.clone(), 0));
            tx.success.push(Mutation::Put(k, owner.to_vec()));
        } else {
            tx.compare.push(Compare::Value(k.clone(), owner.to_vec()));
            tx.success.push(Mutation::Delete(k));
        }
    };
    let nbs = field(doc, "nbs")?;
    let volumes = doc.get("volumes").and_then(Value::as_list).ok_or_else(|| bad("missing volume manifest"))?;
    if codec::unhex::<16>(nbs).is_none() || volumes.is_empty() || volumes.len() > 16 {
        return Err(bad("expected 1..16 NBS volumes"));
    }
    for volume in volumes {
        claim(alloc::format!("owners/nbs/{}/{}", nbs, number(volume, "volume")?));
    }
    if let Some(port) = doc.get("port") {
        let vnet = field(doc, "vnet")?;
        if codec::unhex::<16>(vnet).is_none() { return Err(bad("invalid VNet group")); }
        claim(alloc::format!("owners/vnet/{}/{}", vnet, number(port, "id")?));
    }
    Ok(())
}

fn account(state: &rdb::State, tx: &mut Transaction, doc: &Value, reserve: bool) -> ResultOf<()> {
    exclusive(tx, doc, reserve)?;
    for spare in [false, true] {
        if spare && field(doc, "restart")? != "anywhere" { break; }
        let host = field(doc, if spare { "standby" } else { "host" })?;
        let limit = if reserve {
            member(doc, spare)?;
            Some(counters(doc.get(if spare { "standby_limit" } else { "limit" })
                .ok_or_else(|| bad("missing capacity"))?)?)
        } else { None };
        placement::account(state, tx, host, counters(doc)?, limit)
            .ok_or_else(|| conflict("insufficient or inconsistent resource budget"))?;
    }
    Ok(())
}

pub(super) fn program(state: &rdb::State, p: &mut Params) -> ResultOf<Transaction> {
    let action = p.str("action", 16)?;
    let name = p.str("vm", 128)?;
    if !name.bytes().all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-' | b'.')) {
        return Err(bad("invalid VM name"));
    }
    let expected = p.uint("expected", 0, u64::MAX)?;
    let key = alloc::format!("resources/vm/{}", name).into_bytes();
    let decision = alloc::format!("desired/{}", name).into_bytes();
    let attempts = alloc::format!("attempts/{}", name).into_bytes();
    let released = alloc::format!("released/{}", name).into_bytes();
    let moved = alloc::format!("relocations/{}", name).into_bytes();
    if action == "adopt" {
        let value = p.text("value", 4096)?;
        let doc = spec(value.as_bytes())?;
        let uuid = field(&doc, "uuid")?;
        if expected != 0 || field(&doc, "name")? != name || uuid.len() != 36 ||
            codec::unhex::<32>(field(&doc, "config_sha256")?).is_none() ||
            !uuid.bytes().enumerate().all(|(i, b)| if matches!(i, 8 | 13 | 18 | 23) { b == b'-' }
                  else { b.is_ascii_hexdigit() && !b.is_ascii_uppercase() }) ||
            !matches!(field(&doc, "restart")?, "here" | "never" | "anywhere") {
            return Err(bad("invalid managed VM identity or policy"));
        }
        if field(&doc, "restart")? == "anywhere" && field(&doc, "host")? == field(&doc, "standby")? {
            return Err(bad("standby must be another node"));
        }
        let mut tx = placement::change(state, name, uuid, 0, Some(value.as_bytes()));
        // An older owner may still need control to remove its marker.
        if let Some(e) = state.get(&released) {
            let previous = spec(&e.value)?;
            let k = alloc::format!("unbinding/{}/{}", field(&previous, "host")?, name);
            tx.compare.push(Compare::Modified(k.into_bytes(), 0));
        }
        account(state, &mut tx, &doc, true)?;
        tx.success.push(Mutation::Delete(released));
        tx.compare.push(Compare::Modified(decision.clone(), 0));
        tx.success.push(Mutation::Put(decision, power(p, false)?.as_bytes().to_vec()));
        return Ok(tx);
    }
    if action == "unbound" {
        let host = p.str("host", 63)?;
        let uuid = p.str("uuid", 36)?;
        let e = state.get(&released).ok_or_else(|| conflict("no release"))?;
        let old = spec(&e.value)?;
        if field(&old, "host")? != host || field(&old, "uuid")? != uuid {
            return Err(conflict("different release"));
        }
        let k = alloc::format!("unbinding/{}/{}", host, name).into_bytes();
        return Ok(Transaction { db: state.id(),
            compare: alloc::vec![Compare::Modified(released, e.modified), Compare::Modified(key, 0)],
            success: alloc::vec![Mutation::Delete(k)], failure: Vec::new() });
    }
    let row = state.get(&key).ok_or_else(|| conflict("unmanaged VM"))?;
    let doc = spec(&row.value)?;
    let want = state.get(&decision).filter(|e| e.modified == expected && e.created == row.created)
        .ok_or_else(|| conflict("placement changed"))?;
    let old = core::str::from_utf8(&want.value).map_err(|_| bad("bad decision"))?;
    let spare = old.starts_with("standby-");
    let mut tx = Transaction { db: state.id(), compare: alloc::vec![Compare::Modified(key.clone(), row.modified)],
                               success: Vec::new(), failure: Vec::new() };
    if matches!(action, "permit" | "freeze" | "transfer") {
        let epoch = p.uint("controller_epoch", 1, u64::MAX)?;
        tx.compare.push(Compare::Created(b"leases/nosctl-controller".to_vec(), epoch));
    }
    let binding = |host: &str| alloc::format!("bindings/{}/{}", name, host).into_bytes();
    let quiet = |host: &str| alloc::format!("quiesced/{}/{}", name, host).into_bytes();
    let moving = alloc::format!("moving/{}", name).into_bytes();
    if old == "moving" && action != "settle" {
        return Err(conflict("placement has an unresolved migration"));
    }
    if matches!(action, "permit" | "transfer" | "freeze" | "relocate") {
        for k in ["host", "standby"] {
            if k == "standby" && field(&doc, "restart")? != "anywhere" { break; }
            tx.compare.push(Compare::Value(binding(field(&doc, k)?), row.created.to_le_bytes().to_vec()));
        }
    }
    match action {
        "move" if old == "running" && field(&doc, "restart")? != "anywhere" => {
            if let Some(epoch) = p.opt_uint("controller_epoch", 1, u64::MAX)? {
                tx.compare.push(Compare::Created(b"leases/nosctl-controller".to_vec(), epoch));
            }
            // Hold both budgets until one hypervisor proves execution.
            let value = p.text("value", 4096)?;
            let next = spec(value.as_bytes())?;
            let target = member(&next, false)?;
            let from = field(&doc, "host")?;
            let preserves = |a: &Value, b: &Value| a.as_object().is_some_and(|fields|
                fields.iter().all(|(k, v)| matches!(k.as_str(), "host" | "node" | "limit" | "last_move" | "previous_decision")
                                  || b.get(k) == Some(v)));
            if from == target || !preserves(&doc, &next) || !preserves(&next, &doc)
                || number(&next, "last_move")? != p.uint("move_id", 1, u64::MAX)?
                || number(&next, "previous_decision")? != expected
                || doc.get("last_move") == next.get("last_move") {
                return Err(conflict("invalid live migration target"));
            }
            tx.compare.push(Compare::Value(binding(from), row.created.to_le_bytes().to_vec()));
            tx.compare.push(Compare::Modified(binding(target), 0));
            tx.compare.push(Compare::Modified(moving.clone(), 0));
            account(state, &mut tx, &next, true)?;
            tx.success.push(Mutation::Put(moving, value.as_bytes().to_vec()));
            tx.success.push(Mutation::Put(decision.clone(), b"moving".to_vec()));
        }
        "settle" if old == "moving" => {
            let e = state.get(&moving).filter(|e| e.modified == expected)
                .ok_or_else(|| conflict("no active transfer"))?;
            let next = spec(&e.value)?;
            if number(&next, "last_move")? != p.uint("move_id", 1, u64::MAX)?
                || field(&doc, "uuid")? != p.str("uuid", 36)? {
                return Err(conflict("stale migration receipt"));
            }
            let from = field(&doc, "host")?;
            let to = field(&next, "host")?;
            let host = p.str("host", 63)?;
            let arrived = host == to;
            if !arrived && host != from { return Err(conflict("foreign migration receipt")); }
            if number(if arrived { &next } else { &doc }, "node")? != p.uint("node", 1, u64::MAX)? {
                return Err(conflict("different host incarnation"));
            }
            tx.compare.push(Compare::Modified(moving.clone(), expected));
            tx.compare.push(Compare::Value(binding(from), row.created.to_le_bytes().to_vec()));
            if arrived {
                tx.success.push(Mutation::Put(key, e.value.to_vec()));
                tx.success.push(Mutation::Delete(binding(from)));
                tx.success.push(Mutation::Put(binding(to), row.created.to_le_bytes().to_vec()));
            }
            account(state, &mut tx, if arrived { &doc } else { &next }, false)?;
            tx.success.push(Mutation::Delete(moving));
            tx.success.push(Mutation::Put(decision.clone(), b"running".to_vec()));
        }
        "bound" | "quiesce" => {
            let host = p.str("host", 63)?;
            if field(&doc, "host")? != host && doc.get("standby").and_then(Value::as_str) != Some(host) {
                return Err(conflict("foreign binding"));
            }
            if p.str("uuid", 36)? != field(&doc, "uuid")? { return Err(conflict("wrong binding UUID")); }
            if action == "quiesce" {
                if !old.ends_with("stopped") { return Err(conflict("VM must be stopped before release")); }
                tx.success.push(Mutation::Put(quiet(host), expected.to_le_bytes().to_vec()));
            } else {
                tx.success.push(Mutation::Put(binding(host), row.created.to_le_bytes().to_vec()));
            }
        }
        "power" if old != "fencing" => {
            let new = power(p, spare)?;
            if new.ends_with("running") { member(&doc, spare)?; }
            if old != new { tx.success.push(Mutation::Delete(attempts)); }
            tx.success.push(Mutation::Put(decision.clone(), new.as_bytes().to_vec()));
        }
        "release" if old.ends_with("stopped") => {
            tx = placement::change(state, name, field(&doc, "uuid")?, row.modified, None);
            if state.get(&moved).is_some() { tx.success.push(Mutation::Delete(moved)); }
            tx.success.push(Mutation::Delete(alloc::format!("writers/{}", name).into_bytes()));
            account(state, &mut tx, &doc, false)?;
            for k in ["host", "standby"] {
                if k == "standby" && field(&doc, "restart")? != "anywhere" { break; }
                let host = field(&doc, k)?;
                tx.compare.push(Compare::Value(quiet(host), expected.to_le_bytes().to_vec()));
                tx.success.push(Mutation::Delete(quiet(host)));
            }
            tx.success.push(Mutation::Delete(binding(field(&doc, "host")?)));
            if field(&doc, "restart")? == "anywhere" {
                tx.success.push(Mutation::Delete(binding(field(&doc, "standby")?)));
            }
            // The folder may still be sealed when the client loses this
            // reply. Only the last owner can consume the release on retry.
            let host = field(&doc, if spare { "standby" } else { "host" })?;
            let node = number(&doc, if spare { "standby_id" } else { "node" })?;
            let cluster = field(&doc, "cluster")?;
            if codec::unhex::<16>(cluster).is_none() { return Err(bad("invalid cluster ID")); }
            let receipt = alloc::format!(r#"{{"name":"{}","uuid":"{}","host":"{}","node":"{}","cluster":"{}"}}"#,
                                        name, field(&doc, "uuid")?, host, node, cluster);
            tx.success.push(Mutation::Put(alloc::format!("unbinding/{}/{}",host,name).into_bytes(),
                                          row.created.to_le_bytes().to_vec()));
            tx.success.push(Mutation::Put(released, receipt.into_bytes()));
            tx.success.push(Mutation::Delete(decision.clone()));
        }
        "relocate" if old == "stopped" && field(&doc, "restart")? == "anywhere" => {
            let uuid = field(&doc, "uuid")?;
            if p.str("host", 63)? != member(&doc, true)? || p.str("uuid", 36)? != uuid {
                return Err(conflict("wrong relocation target"));
            }
            // Both start reservations were held while observing an empty
            // VM slot at this decision. Any intervening start invalidates
            // the two attestations through the decision revision below.
            for k in ["host", "standby"] {
                let key = quiet(field(&doc, k)?);
                tx.compare.push(Compare::Value(key.clone(), expected.to_le_bytes().to_vec()));
                tx.success.push(Mutation::Delete(key));
            }
            tx.compare.push(Compare::Modified(moved.clone(), 0));
            tx.success.push(Mutation::Put(moved, uuid.as_bytes().to_vec()));
            // The destination may open idle disks only. Discard all
            // previous session proofs, including those for the source.
            tx.success.push(Mutation::Delete(alloc::format!("writers/{}", name).into_bytes()));
            tx.success.push(Mutation::Delete(attempts));
            tx.success.push(Mutation::Put(decision.clone(), power(p, true)?.as_bytes().to_vec()));
        }
        "freeze" if old == "running" && field(&doc, "restart")? == "anywhere" => {
            member(&doc, true)?;
            tx.success.push(Mutation::Put(decision.clone(), b"fencing".to_vec()));
        }
        "transfer" if old == "fencing" => {
            member(&doc, true)?;
            let proof = p.str("proof", 128)?;
            tx.success.push(Mutation::Put(alloc::format!("fences/{}", name).into_bytes(),
                alloc::format!("{}:{}", expected, proof).into_bytes()));
            tx.success.push(Mutation::Delete(attempts));
            tx.success.push(Mutation::Put(decision.clone(), b"standby-running".to_vec()));
        }
        "permit" if old != "fencing" => {
            let start = old.ends_with("running");
            let host = if start { member(&doc, spare)? } else { field(&doc, if spare { "standby" } else { "host" })? };
            if p.str("host", 63)? != host || p.str("uuid", 36)? != field(&doc, "uuid")? ||
                p.bool("start")? != start {
                return Err(conflict("wrong power transition or owner"));
            }
            if start && field(&doc, "restart")? == "anywhere" {
                let writers = p.text("writers", 6144)?;
                let saved = spec(writers.as_bytes())?;
                if field(&saved,"uuid")? != field(&doc,"uuid")? ||
                    saved.get("disks").and_then(Value::as_list).map(<[_]>::len)
                    != doc.get("volumes").and_then(Value::as_list).map(<[_]>::len) {
                    return Err(bad("inconsistent disk receipts"));
                }
                tx.success.push(Mutation::Put(alloc::format!("writers/{}", name).into_bytes(),
                                               writers.as_bytes().to_vec()));
            }
            // One permit per expected attempt. Retrying a delayed command
            // cannot spend another attempt, even under the same lease.
            let prior = state.get(&attempts);
            let rev = p.uint("attempt", 0, u64::MAX)?;
            let count = if let Some(e) = prior.filter(|e| e.modified > expected) {
                let s = core::str::from_utf8(&e.value).map_err(|_| bad("bad attempt"))?;
                s.parse::<u64>().map_err(|_| bad("bad attempt"))?
            } else { 0 };
            let max = if start && field(&doc, "restart")? == "never" { 1 } else { 5 };
            if count >= max { return Err(conflict("attempt budget exhausted, change desired state")); }
            tx.compare.push(Compare::Modified(attempts.clone(), rev));
            tx.success.push(Mutation::Put(attempts, alloc::format!("{}", count + 1).into_bytes()));
        }
        _ => return Err(conflict("illegal placement transition")),
    }
    tx.compare.push(Compare::Modified(decision, expected));
    Ok(tx)
}
