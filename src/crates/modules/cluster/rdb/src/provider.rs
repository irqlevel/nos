//! Management API for an explicitly selected database. Reads go through a
//! Raft read barrier. Every change to an existing database pins its UUID.

mod managed;
mod admin;

use alloc::{string::String, sync::Arc, vec::Vec};
use kcore::mgmt::{Call, Kind, Method, Provider, Status, Writer};
use mgmtwire::{Invalid, Limits, Params, Value};
use raft::StateMachine;
use rdb::{Compare, Mutation, Query, Transaction};
use rdb::replica::{Answer, Command};

use crate::{Database, NAME_MAX, NONE};

const METHODS: [Method; 18] = [
    Method { name: "list", kind: Kind::Read },
    Method { name: "status", kind: Kind::Read },
    Method { name: "init", kind: Kind::Action },
    Method { name: "member_add", kind: Kind::Job },
    Method { name: "member_remove", kind: Kind::Action },
    Method { name: "get", kind: Kind::Read },
    Method { name: "scan", kind: Kind::Read },
    Method { name: "watch", kind: Kind::Read },
    Method { name: "lease", kind: Kind::Action },
    Method { name: "put", kind: Kind::Action },
    Method { name: "delete", kind: Kind::Action },
    Method { name: "txn", kind: Kind::Action },
    Method { name: "shard_txn", kind: Kind::Action },
    Method { name: "placement", kind: Kind::Action },
    Method { name: "restore", kind: Kind::Action },
    Method { name: "catalog", kind: Kind::Action },
    Method { name: "checkpoint", kind: Kind::Action },
    Method { name: "intent", kind: Kind::Action },
];

pub fn register(slots: Vec<Arc<Database>>) -> Result<Provider, Status> {
    Provider::register("rdb", &METHODS, include_str!("rdb.descriptor.json"), move |m, data, call| {
        let result = if data.is_empty() { Ok(Value::Null) }
            else { mgmtwire::json::parse(data, &Limits::PARAMS).map_err(|_| bad("invalid RDB parameters")) };
        match result.and_then(|v| serve(&slots, m, Params::new(&v)?, call)) {
            Ok(s) => s,
            Err(Failure(status, why)) => {
                call.json(|w| status.write_error(w, &why, None));
                status
            }
        }
    })
}

struct Failure(Status, String);
type ResultOf<T> = Result<T, Failure>;

impl From<Invalid<'_>> for Failure {
    fn from(e: Invalid) -> Self { Failure(Status::Invalid, alloc::format!("{} {}", e.field, e.why)) }
}

impl From<String> for Failure {
    fn from(why: String) -> Self { Failure(Status::Failed, why) }
}

fn bad(why: &str) -> Failure { Failure(Status::Invalid, String::from(why)) }
fn conflict(why: &str) -> Failure { Failure(Status::Conflict, String::from(why)) }

fn reply(call: &mut Call, write: impl FnOnce(&mut Writer)) -> ResultOf<Status> {
    Ok(if call.json(|w| { w.begin_object(); write(w); w.end_object(); }) { Status::Ok } else { Status::TooLarge })
}

fn user_key(p: &mut Params) -> ResultOf<Vec<u8>> {
    let k = p.str("key", rdb::KEY_MAX)?;
    if !k.starts_with("user/") { return Err(bad("write keys under user/")); }
    Ok(k.as_bytes().to_vec())
}

fn branch(ops: &[Value]) -> ResultOf<Vec<Mutation>> {
    let mut result = Vec::new();
    for op in ops {
        let mut p = Params::new(op)?;
        let key = user_key(&mut p)?;
        result.push(match p.str("op", 16)? {
            "put" => Mutation::Put(key, p.any("value", rdb::VALUE_MAX)?.as_bytes().to_vec()),
            "delete" => Mutation::Delete(key),
            "counter" => Mutation::Put(key, p.uint("value", 0, u64::MAX)?.to_le_bytes().to_vec()),
            "add" => Mutation::Add { key, delta: p.signed_decimal("delta")?,
                                     min: p.uint("min", 0, u64::MAX)?, max: p.uint("max", 0, u64::MAX)? },
            _ => return Err(bad("unknown mutation")),
        });
        p.finish()?;
    }
    Ok(result)
}

fn program(db: rdb::Id, text: &str) -> ResultOf<Transaction> {
    let value = mgmtwire::json::parse(text.as_bytes(), &Limits::PARAMS).map_err(|_| bad("invalid transaction JSON"))?;
    let mut p = Params::new(&value)?;
    let mut compare = Vec::new();
    for op in p.list("compare", rdb::OPS_MAX)? {
        let mut c = Params::new(op)?;
        compare.push(match c.str("op", 16)? {
            "revision" => Compare::Revision(c.uint("revision", 0, u64::MAX)?),
            "modified" => Compare::Modified(user_key(&mut c)?, c.uint("revision", 0, u64::MAX)?),
            "created" => Compare::Created(user_key(&mut c)?, c.uint("revision", 1, u64::MAX)?),
            "value" => Compare::Value(user_key(&mut c)?, c.any("value", rdb::VALUE_MAX)?.as_bytes().to_vec()),
            "lease" => Compare::Created(rdb::lease::key(c.str("lease", 64)?).ok_or_else(|| bad("invalid lease"))?,
                                        c.uint("epoch", 1, u64::MAX)?),
            "empty" => Compare::Empty(user_key(&mut c)?),
            _ => return Err(bad("unknown comparison")),
        });
        c.finish()?;
    }
    let success = branch(p.list("success", rdb::OPS_MAX)?)?;
    let failure = branch(p.list("failure", rdb::OPS_MAX)?)?;
    p.finish()?;
    Ok(Transaction { db, compare, success, failure })
}

// Internal coordinator and participant RPC. Physical storage is isolated
// from user transactions, VM metadata and controller leases. Only the
// trusted coordinator submits these compare-on-version batches.
fn shard_txn(db: rdb::Id, text: &str) -> ResultOf<Transaction> {
    let v = mgmtwire::json::parse(text.as_bytes(), &Limits::PARAMS).map_err(|_| bad("bad shard batch"))?;
    let mut p = Params::new(&v)?;
    let mut compare = Vec::new();
    let mut success = Vec::new();
    for op in p.list("changes", rdb::OPS_MAX)? {
        let mut c = Params::new(op)?;
        let key = c.str("key", rdb::KEY_MAX)?;
        if !key.starts_with("shards/") { return Err(bad("not a shard key")); }
        let k = key.as_bytes().to_vec();
        compare.push(Compare::Modified(k.clone(), c.uint("revision", 0, u64::MAX)?));
        match c.str("op", 8)? {
            "put" => success.push(Mutation::Put(k, c.any("value", rdb::VALUE_MAX)?.as_bytes().to_vec())),
            "delete" => success.push(Mutation::Delete(k)),
            "check" => {}
            _ => return Err(bad("unknown shard mutation")),
        }
        c.finish()?;
    }
    p.finish()?;
    if success.is_empty() { return Err(bad("empty shard batch")); }
    Ok(Transaction { db, compare, success, failure: Vec::new() })
}

fn rows(w: &mut Writer, page: &rdb::Page) {
    w.field_uint("revision", page.revision);
    w.field_bool("more", page.more);
    w.key("entries");
    w.begin_list();
    for row in &page.entries {
        w.begin_object();
        w.field_str("key", &String::from_utf8_lossy(&row.key));
        if let Ok(value) = core::str::from_utf8(&row.value) { w.field_str("value", value); }
        else { w.field_str("hex", &codec::hex(&row.value)); }
        if let Ok(bytes) = row.value.as_ref().try_into() { w.field_uint("as_u64", u64::from_le_bytes(bytes)); }
        if row.key.starts_with(b"capacity/") && row.value.len() == 16 {
            if let (Ok(cpu), Ok(ram)) = (row.value[..8].try_into(), row.value[8..].try_into()) {
                w.field_uint("reserved_cpus", u64::from_le_bytes(cpu));
                w.field_uint("reserved_mib", u64::from_le_bytes(ram));
            }
        }
        w.field_uint("created", row.created);
        w.field_uint("modified", row.modified);
        w.field_uint("version", row.version);
        w.end_object();
    }
    w.end_list();
}

/// A control checkpoint can extend a journal but cannot rewrite its plan,
/// identity or earlier receipts. The version check and all derived records
/// commit in one Raft entry. No claim is ever dropped on a timeout.
fn checkpoint(state: &rdb::State, id: u64, expected: u64, value: &str) -> ResultOf<Transaction> {
    let parse = |b: &[u8]| mgmtwire::json::parse(b, &Limits::PARAMS).map_err(|_| bad("invalid checkpoint"));
    let doc = parse(value.as_bytes())?;
    let key = alloc::format!("operations/{}", id).into_bytes();
    if doc.get("id").and_then(Value::as_u64) != Some(id)
        || doc.get("cluster").and_then(Value::as_str).and_then(codec::unhex::<16>).is_none() {
        return Err(bad("operation identity mismatch"));
    }
    let old = match state.get(&key) {
        Some(e) if e.modified == expected => Some(parse(&e.value)?),
        None if expected == 0 => None,
        _ => return Err(conflict("operation changed")),
    };
    if let Some(prior) = &old {
        if prior.get("complete").is_some() || !prior.as_object().is_some_and(|fields|
            fields.iter().all(|(k, v)| doc.get(k) == Some(v))) {
            return Err(conflict("checkpoint would replace earlier evidence"));
        }
    }
    let plan = doc.get("plan").ok_or_else(|| bad("missing plan"))?;
    let field = |k| plan.get(k).and_then(Value::as_str).ok_or_else(|| bad("incomplete operation plan"));
    let complete = doc.get("complete").and_then(Value::as_bool) == Some(true);
    if doc.get("complete").is_some() && !complete {
        return Err(bad("complete must be true or omitted"));
    }
    let mut compare = alloc::vec![Compare::Modified(key.clone(), expected)];
    let mut success = alloc::vec![Mutation::Put(key, value.as_bytes().to_vec())];
    if field("kind")? == "job" && field("method")? == "create" && doc.get("sent-run").is_some() {
        // Serialize creates on a selected node until the host has made its
        // final capacity check. Also protect the name across destinations.
        let node = field("host")?;
        let vm = field("resource")?;
        if !members::valid_name(node) || vm.is_empty() || vm.len() > 128 {
            return Err(bad("invalid reservation identity"));
        }
        if !complete {
            compare.push(Compare::Modified(alloc::format!("resources/vm/{}", vm).into_bytes(), 0));
            if !old.as_ref().is_some_and(|v| v.get("sent-run").is_some()) {
                if let Some(rev) = plan.get("capacity_revision").and_then(Value::as_u64) {
                    compare.push(Compare::Modified(rdb::placement::budget(node), rev));
                }
            }
        }
        let held = old.as_ref().is_some_and(|v| v.get("sent-run").is_some());
        for claim in [alloc::format!("reservations/node/{}", node), alloc::format!("reservations/vm/{}", vm)] {
            let k = claim.into_bytes();
            if held {
                compare.push(Compare::Value(k.clone(), id.to_le_bytes().to_vec()));
                if complete { success.push(Mutation::Delete(k)); }
            } else if !complete {
                compare.push(Compare::Modified(k.clone(), 0));
                success.push(Mutation::Put(k, id.to_le_bytes().to_vec()));
            }
        }
    }
    if field("kind")? == "apply" && complete {
        let params = plan.get("params").ok_or_else(|| bad("missing network spec"))?;
        let network = params.get("name").and_then(Value::as_str).ok_or_else(|| bad("missing network name"))?;
        let group = params.get("group_id").and_then(Value::as_str).ok_or_else(|| bad("missing VNet ID"))?;
        let version = plan.get("control_version").and_then(Value::as_u64).ok_or_else(|| bad("missing CAS revision"))?;
        if codec::unhex::<16>(group).is_none() || !members::valid_name(network)
            || doc.get("accepted").and_then(Value::as_u64).unwrap_or(0) == 0 {
            return Err(bad("incomplete network receipt"));
        }
        let k = alloc::format!("resources/vnet/{}/{}", group, network).into_bytes();
        compare.push(Compare::Modified(k.clone(), version));
        success.push(Mutation::Put(k, value.as_bytes().to_vec()));
    }
    Ok(Transaction { db: state.id(), compare, success, failure: Vec::new() })
}

/// Reject offers to a registry member that is fenced for evacuation.
fn may_join(host: &str) -> ResultOf<()> {
    available(host, None)
}

fn available(host: &str, identity: Option<(&str, u64)>) -> ResultOf<()> {
    const MAX: usize = 512 * 1024;
    let mut data = Vec::new();
    let status = kcore::mgmt::call("cluster", "inventory", b"{}", MAX, &mut |b| {
        if data.try_reserve(b.len()).is_err() { return false; }
        data.extend_from_slice(b);
        true
    });
    let limits = Limits { bytes: MAX, values: 32768, ..Limits::PARAMS };
    if status != Status::Ok || !mgmtwire::json::parse(&data, &limits).ok().is_some_and(|v| {
        v.get("confirmed").and_then(Value::as_bool) == Some(true)
            && identity.is_none_or(|(cluster, _)| v.get("cluster_id").and_then(Value::as_str) == Some(cluster))
            && v.get("hosts").and_then(Value::as_list).unwrap_or_default().iter().any(|h| {
                h.get("name").and_then(Value::as_str) == Some(host)
                    && identity.is_none_or(|(_, id)| h.get("node").and_then(Value::as_u64) == Some(id))
                    && h.get("maintenance").and_then(Value::as_bool) == Some(false)
            })
    }) {
        return Err(conflict("registry member unavailable or in maintenance"));
    }
    Ok(())
}

fn serve(slots: &[Arc<Database>], method: &str, mut p: Params, call: &mut Call) -> ResultOf<Status> {
    if method == "list" {
        p.finish()?;
        // An offer is persisted before its recipient has the initial log.
        let mut offers = Vec::new();
        for db in slots {
            offers.push(raftmember::offered::MemberFile::read(&db.group.dir)?);
        }
        return reply(call, |w| {
            w.key("databases");
            w.begin_list();
            for (db, offer) in slots.iter().zip(&offers) {
                let v = db.group.view();
                w.begin_object();
                w.field_str("name", &db.name);
                let group = v.as_ref().and_then(|v| v.state.members().group());
                if let Some(id) = group.map(|g| g.id).or_else(|| offer.as_ref().map(|m| m.group)) {
                    w.field_str("group_id", &codec::hex(&id));
                }
                w.field_bool("joining", group.is_none() && offer.is_some());
                w.field_bool("member", v.is_some() || offer.is_some());
                w.field_uint("snapshot_limit", raftmember::snapshot_limit());
                w.field_uint("snapshot_required", rdb::replica::SNAPSHOT_REQUIRED);
                if let Some(why) = db.group.runner.held() { w.field_str("reason", &why); }
                w.field_bool("stopped", db.group.runner.held().is_some() || v.is_some_and(|v| v.stopped.is_some()));
                w.end_object();
            }
            w.end_list();
        });
    }
    let name = p.str("name", NAME_MAX)?;
    let slot = slots.iter().find(|s| s.name == name).ok_or_else(|| bad("unknown RDB slot"))?;
    if method == "init" {
        if raftmember::snapshot_limit() < rdb::replica::SNAPSHOT_REQUIRED {
            return Err(conflict("insufficient snapshot budget for RDB"));
        }
        p.finish()?;
        may_join(&raftmember::ipcnet::identity()?.name)?;
        let made = raftmember::offered::init(slot, name, NONE)?;
        return reply(call, |w| {
            w.field_str("name", name);
            w.field_str("group_id", &codec::hex(&made.group));
            w.field_uint("member", made.member);
        });
    }

    let view = slot.group.confirmed(NONE)?;
    let state = view.state.database().ok_or_else(|| conflict(NONE))?;
    let db = state.id();
    let roll = view.state.members();
    if roll.member_of_id(view.node).is_none() { return Err(conflict(NONE)); }
    if method == "status" {
        p.finish()?;
        return reply(call, |w| {
            w.field_str("name", name);
            w.field_uint("keys", state.keys() as u64);
            w.field_uint("bytes", state.size());
            w.field_uint("snapshot_limit", raftmember::snapshot_limit());
            w.field_uint("snapshot_required", rdb::replica::SNAPSHOT_REQUIRED);
            w.field_uint("snapshots_given_up", view.snapshots_given_up);
            w.field_uint("revision", state.revision());
            w.field_uint("watch_floor", state.watch_floor());
            if let Some(marker) = state.get(rdb::replica::RESTORING) {
                w.field_str("restoring", &String::from_utf8_lossy(&marker.value));
            }
            if name == "control" { w.field_uint("history_keep", crate::maintenance::KEEP as u64); }
            raftmember::offered::inventory(w, &view, &[], |_| false);
        });
    }
    if codec::unhex(p.str("group_id", 32)?) != Some(db) { return Err(conflict("database UUID changed")); }
    if matches!(method, "member_add" | "member_remove") {
        let host = p.str("host", members::NAME_MAX)?;
        let id = if method == "member_add" {
            p.finish()?;
            may_join(host)?;
            slot.group.add(host, &|| call.cancelled(), NONE)?
        } else {
            let member = p.uint("member", 1, u64::MAX)?;
            p.finish()?;
            if roll.members().len() <= 1 || roll.member(host).is_none_or(|m| m.id != member) {
                return Err(conflict("last member or membership changed"));
            }
            if view.state.assigned(host) { return Err(conflict("release managed VMs on this member first")); }
            slot.group.ask(&Command::Retire { host: String::from(host), member }, NONE)?
        };
        return reply(call, |w| { w.field_str("host", host); w.field_uint("member", id); });
    }
    if method != "restore" && state.get(rdb::replica::RESTORING).is_some() {
        return Err(conflict("database restore in progress"));
    }
    if method == "watch" {
        let prefix = p.opt_str("prefix", rdb::KEY_MAX)?.unwrap_or("");
        let after = p.uint("after", 0, u64::MAX)?;
        p.finish()?;
        let page = state.watch(prefix.as_bytes(), after).map_err(|why| match why {
            rdb::CursorError::Compacted => conflict("Compacted: rescan the prefix and resume from its revision"),
            rdb::CursorError::Future => conflict("watch cursor ahead of database"),
        })?;
        return reply(call, |w| {
            w.field_uint("revision", page.revision);
            w.field_bool("more", page.more);
            w.key("batches");
            w.begin_list();
            for batch in &page.batches {
                w.begin_object();
                w.field_uint("revision", batch.revision);
                w.key("changes");
                w.begin_list();
                for change in &batch.changes {
                    w.begin_object();
                    w.field_str("key", &String::from_utf8_lossy(&change.key));
                    w.field_bool("deleted", change.deleted);
                    w.end_object();
                }
                w.end_list();
                w.end_object();
            }
            w.end_list();
        });
    }
    if matches!(method, "get" | "scan") {
        let q = if method == "get" {
            Query::Get { db, key: p.str("key", rdb::KEY_MAX)?.as_bytes().to_vec() }
        } else {
            Query::List { db, prefix: p.opt_str("prefix", rdb::KEY_MAX)?.unwrap_or("").as_bytes().to_vec(),
                          after: p.opt_str("after", rdb::KEY_MAX)?.unwrap_or("").as_bytes().to_vec(),
                          revision: p.opt_uint("revision", 0, u64::MAX)?.unwrap_or(0),
                          limit: p.opt_uint("limit", 1, rdb::PAGE_MAX as u64)?.unwrap_or(64) as u16 }
        };
        p.finish()?;
        let data = state.query(&q.encode().ok_or_else(|| bad("invalid cursor"))?);
        let page = rdb::decode_page(&data).ok_or_else(|| bad("invalid page"))?
            .map_err(|_| conflict("revision changed, restart the scan"))?;
        return reply(call, |w| rows(w, &page));
    }
    let mut epoch = None;
    let tx = if method == "lease" {
        let lease = p.str("lease", 64)?;
        let owner = p.str("owner", 64)?;
        let (expected, ttl) = match p.str("action", 8)? {
            "grant" => (0, Some(p.uint("ttl", 1, rdb::lease::MAX_TTL)?)),
            "renew" => (p.uint("expected", 1, u64::MAX)?, Some(p.uint("ttl", 1, rdb::lease::MAX_TTL)?)),
            "revoke" => (p.uint("expected", 1, u64::MAX)?, None),
            _ => return Err(bad("expected grant, renew or revoke")),
        };
        let tx = rdb::lease::change(state, lease, owner, expected, ttl).map_err(conflict)?;
        epoch = Some(rdb::lease::key(lease).and_then(|k| state.get(&k)).map_or(0, |e| e.created));
        tx
    } else if method == "restore" {
        if name == "control" { return Err(bad("use an empty application database")); }
        admin::restore(state, &mut p)?
    } else if method == "catalog" {
        if name != "control" { return Err(bad("catalog belongs to control")); }
        admin::catalog(state, &mut p)?
    } else if method == "txn" {
        program(db, p.text("program", 16 * 1024)?)?
    } else if method == "shard_txn" {
        shard_txn(db, p.text("program", 16 * 1024)?)?
    } else if method == "placement" {
        if name != "control" { return Err(bad("placements belong to control")); }
        managed::program(state, &mut p)?
    } else if method == "intent" {
        if name != "control" { return Err(bad("resource intents belong to control")); }
        admin::intent(state, &mut p)?
    } else if method == "checkpoint" {
        if name != "control" { return Err(bad("operations belong to control")); }
        let mut tx = checkpoint(state, p.uint("operation", 1, u64::MAX)?, p.uint("expected", 0, u64::MAX)?,
                                p.any("value", rdb::VALUE_MAX)?)?;
        if let Some(epoch) = p.opt_uint("controller_epoch", 1, u64::MAX)? {
            tx.compare.push(Compare::Created(b"leases/nosctl-controller".to_vec(), epoch));
        } else if let Some(epoch) = p.opt_uint("observer_epoch", 1, u64::MAX)? {
            tx.compare.push(Compare::Created(b"leases/nosctl-observer".to_vec(), epoch));
        }
        tx
    } else {
        let key = user_key(&mut p)?;
        let expected = p.uint("expected", 0, u64::MAX)?;
        let compare = alloc::vec![Compare::Modified(key.clone(), expected)];
        let op = if method == "delete" {
            Mutation::Delete(key)
        } else {
            let value = p.any("value", rdb::VALUE_MAX)?;
            Mutation::Put(key, value.as_bytes().to_vec())
        };
        Transaction { db, compare, success: alloc::vec![op], failure: Vec::new() }
    };
    p.finish()?;
    let bytes = tx.encode().ok_or_else(|| bad("invalid or oversized transaction"))?;
    let mut pins = Vec::new();
    if method == "placement" {
        for op in &tx.success {
            if let Mutation::Put(k, _) = op {
                if let Some(name) = k.strip_prefix(b"capacity/") {
                    let host = core::str::from_utf8(name).map_err(|_| bad("invalid host"))?;
                    // Local replicas keep their retirement interlock. A compute-only
                    // owner uses the authenticated RDB route and registry incarnation.
                    if let Some(m) = roll.member(host) { pins.push((String::from(host), m.id)); }
                }
            }
        }
    }
    let cmd = if method == "restore" { Command::Restore(bytes) }
        else if pins.is_empty() { Command::Txn(bytes) }
        else { Command::Reserve { members: pins, txn: bytes } };
    let response = raftmember::ask(&slot.group.runner.shared, &cmd, NONE)?;
    let Answer::Txn(bytes) = response else { return Err(conflict("RDB refused transaction")) };
    let c = rdb::decode_commit(&bytes).ok_or_else(|| conflict("invalid transaction result"))?
        .map_err(|e| conflict(&alloc::format!("RDB refused transaction: {:?}", e)))?;
    if method != "txn" && !c.matched { return Err(conflict("key revision changed")); }
    reply(call, |w| {
        w.field_uint("revision", c.revision);
        if let Some(old) = epoch { w.field_uint("epoch", if old == 0 { c.revision } else { old }); }
        w.field_bool("matched", c.matched);
        w.field_uint("changed", u64::from(c.changed));
    })
}
