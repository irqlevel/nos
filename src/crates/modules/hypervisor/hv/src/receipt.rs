//! The control database holds at most one create reservation per host.
//! Keep one durable high-water mark per control UUID. Never persist job
//! arguments here. Both admission and closing an unsent request take the
//! same mutex as the worker's first transition, before any VM side effect.

use crate::{managed, provider, store, State};
use alloc::{format, string::String, vec::Vec};
use kcore::{fs, mgmt::{self, Call, Status}};
use mgmtwire::{Limits, Params, Value};

const DIR: &str = "/etc/hv/requests";

#[derive(PartialEq)]
struct Key {
    rev: u64,
    op: u64,
    boot: String,
    name: String,
}

struct Receipt {
    key: Key,
    id: u64,
    phase: String,
    digest: String,
}

fn invalid(e: mgmtwire::Invalid) -> String {
    format!("{} {}", e.field, e.why)
}

fn identity(p: &mut Params, name: &str) -> Result<(String, Key), String> {
    let group = p.str("control_group", 32).map_err(invalid)?;
    let boot = p.str("owner_boot", 16).map_err(invalid)?;
    let uuid = codec::unhex::<16>(group).ok_or("invalid control UUID")?;
    if codec::unhex::<8>(boot).is_none() || !store::valid_name(name) {
        return Err(String::from("invalid create identity"));
    }
    Ok((format!("{}/{}", DIR, codec::hex(&uuid)), Key {
        rev: p.uint("claim_rev", 1, u64::MAX).map_err(invalid)?,
        op: p.uint("operation_id", 1, u64::MAX).map_err(invalid)?,
        boot: String::from(boot),
        name: String::from(name),
    }))
}

impl Receipt {
    fn load(path: &str) -> Result<Option<Self>, String> {
        let b = match fs::read(path, 512) {
            Ok(b) => b,
            Err(kcore::error::Error::NotFound) => return Ok(None),
            Err(e) => return Err(format!("cannot read create receipt: {}", e)),
        };
        let bad = "invalid create receipt";
        let fields: Vec<_> = core::str::from_utf8(&b).map_err(|_| bad)?.split(' ').collect();
        let [rev, op, boot, name, id, phase, digest] = fields.as_slice() else { return Err(String::from(bad)) };
        let id = id.parse().map_err(|_| bad)?;
        if !matches!(*phase, "absent" | "queued" | "running" | "ok" | "failed" | "interrupted")
            || (*phase == "absent") != (id == 0) || codec::unhex::<8>(boot).is_none()
            || !store::valid_name(name) || (*phase != "absent" && codec::unhex::<32>(digest).is_none()) {
            return Err(String::from(bad));
        }
        let key = Key { rev: rev.parse().map_err(|_| bad)?, op: op.parse().map_err(|_| bad)?,
                        boot: String::from(*boot), name: String::from(*name) };
        Ok(Some(Self { key, id, phase: String::from(*phase), digest: String::from(*digest) }))
    }

    fn save(&self, path: &str, fresh: bool) -> Result<(), String> {
        let k = &self.key;
        let s = format!("{} {} {} {} {} {} {}", k.rev, k.op, k.boot, k.name, self.id, self.phase, self.digest);
        // An unsuccessful lookup must never overwrite an unreadable slot.
        let result = if fresh {
            store::make_dirs(DIR).and_then(|_| fs::create(path, s.as_bytes()))
        } else {
            fs::write(path, s.as_bytes())
        };
        result.map_err(|e| format!("cannot persist create receipt: {}", e))
    }

    fn pending(&self) -> bool { matches!(self.phase.as_str(), "queued" | "running") }

    fn refresh(&mut self, path: &str, boot: &str) -> Result<(), String> {
        if !self.pending() { return Ok(()); }
        if self.key.boot == boot {
            // A job can fail before entering the provider. Only completed
            // jobs can be evicted. An unavailable job table proves nothing.
            let mut answer = Vec::new();
            let limits = Limits { bytes: 512 * 1024, values: 32768, ..Limits::PARAMS };
            match mgmt::job(self.id, u64::MAX, &mut |b| {
                if b.len() > limits.bytes - answer.len() || answer.try_reserve(b.len()).is_err() { return false; }
                answer.extend_from_slice(b);
                true
            }) {
                Status::NotFound => {}
                Status::Ok => {
                    let v = mgmtwire::json::parse(&answer, &limits).map_err(|_| "invalid job response")?;
                    if v.get("state").and_then(Value::as_str) != Some("done") { return Ok(()); }
                }
                _ => return Err(String::from("job history unavailable")),
            }
        }
        self.phase = String::from("interrupted");
        self.save(path, false)
    }
}

fn handle(state: &State, submit: bool, raw: &[u8]) -> Result<(u64, String), String> {
    let doc = mgmtwire::json::parse(raw, &Limits::PARAMS).map_err(|_| "invalid parameters")?;
    let mut p = Params::new(&doc).map_err(invalid)?;
    let name = p.str("name", store::NAME_MAX).map_err(invalid)?;
    let (path, key) = identity(&mut p, name)?;
    let seal = if submit { false } else {
        let seal = p.bool("seal").map_err(invalid)?;
        p.finish().map_err(invalid)?;
        seal
    };
    let info = managed::request("system", "info", |_| {})?;
    let boot = info.get("boot_id").and_then(Value::as_str).ok_or("missing boot ID")?;
    let digest = store::fingerprint(core::str::from_utf8(raw).map_err(|_| "invalid create request")?);
    let _hold = state.receipts.lock();
    let old = Receipt::load(&path)?;
    let fresh = old.is_none();
    if let Some(mut r) = old {
        if key.rev < r.key.rev || (key.rev == r.key.rev && key != r.key) {
            return Err(String::from("stale or conflicting reservation"));
        }
        r.refresh(&path, boot)?;
        if key == r.key {
            if submit && (r.digest != digest || key.boot != boot || r.id == 0) {
                return Err(String::from("closed or different request"));
            }
            return Ok((r.id, r.phase));
        }
        if r.pending() { return Err(String::from("previous creation pending")); }
    }
    let (id, phase) = if submit {
        if key.boot != boot { return Err(String::from("owner rebooted")); }
        // The worker needs this lock to claim the queued record. If the
        // write fails, it cannot create a VM without that record.
        (mgmt::job_start("vm", "create", raw).map_err(|s| String::from(s.name()))?, "queued")
    } else if seal {
        (0, "absent")
    } else {
        return Ok((0, String::from("missing")));
    };
    let r = Receipt { key, id, phase: String::from(phase), digest };
    r.save(&path, fresh)?;
    Ok((id, r.phase))
}

pub fn action(state: &State, method: &str, raw: &[u8], call: &mut Call) -> Status {
    match handle(state, method == "submit", raw) {
        Ok((id, phase)) => provider::answer(call, |w| {
            w.begin_object();
            w.field_uint("id", id);
            w.field_str("state", &phase);
            w.end_object();
        }),
        Err(why) => provider::refuse(call, Status::Conflict, &why, None),
    }
}

pub fn execute(state: &State, mut p: Params, doc: &Value, raw: &[u8], call: &mut Call) -> Status {
    let mut claim = || -> Result<(String, Receipt), String> {
        let text = core::str::from_utf8(raw).map_err(|_| "invalid request")?;
        let name = doc.get("name").and_then(Value::as_str).ok_or("missing name")?;
        let (path, key) = identity(&mut p, name)?;
        let info = managed::request("system", "info", |_| {})?;
        if info.get("boot_id").and_then(Value::as_str) != Some(&key.boot) {
            return Err(String::from("stale create job"));
        }
        let _hold = state.receipts.lock();
        let mut r = Receipt::load(&path)?.ok_or("missing create receipt")?;
        if r.key != key || r.phase != "queued" || r.digest != store::fingerprint(text) {
            return Err(String::from("unclaimed create job"));
        }
        r.phase = String::from("running");
        r.save(&path, false)?;
        Ok((path, r))
    };
    let (path, mut r) = match claim() {
        Ok(pair) => pair,
        Err(why) => return provider::refuse(call, Status::Conflict, &why, None),
    };
    let status = provider::create(state, p, call, false);
    let _hold = state.receipts.lock();
    r.phase = String::from(if status == Status::Ok { "ok" } else { "failed" });
    if r.save(&path, false).is_err() { return Status::Failed; }
    status
}
