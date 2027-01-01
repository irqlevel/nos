//! Execution of an explicitly adopted VM. A durable binding closes the
//! ordinary start path. The power job consumes a single conditional permit
//! on a confirmed control member while holding the VM name. No timer can
//! authorize a standby. An unplanned transfer requires a power fence.

use alloc::{format, string::String, sync::Arc, vec::Vec};
use kcore::mgmt::{Call, Kind, Method, Provider, Status, Writer};
use rdbclient::Database;
use mgmtwire::{Limits, Params, Value};
use crate::{config, guest::Spec, provider, store::{self, Folder}, State};

pub(crate) mod standby;

const METHODS: [Method; 14] = [
    Method { name: "standby_prepare", kind: Kind::Action },
    Method { name: "seed_digest", kind: Kind::Read },
    Method { name: "settle", kind: Kind::Action },
    Method { name: "control", kind: Kind::Read },
    Method { name: "settings_check", kind: Kind::Read },
    Method { name: "settings_apply", kind: Kind::Action },
    Method { name: "forward_check", kind: Kind::Read },
    Method { name: "forward_apply", kind: Kind::Action },
    Method { name: "submit", kind: Kind::Action },
    Method { name: "receipt", kind: Kind::Action },
    Method { name: "bind", kind: Kind::Action },
    Method { name: "quiesce", kind: Kind::Action },
    Method { name: "unbind", kind: Kind::Action },
    Method { name: "power", kind: Kind::Job },
];

pub(crate) fn request(provider: &str, method: &str, write: impl FnOnce(&mut Writer)) -> Result<Value, String> {
    let mut body = Vec::new();
    let mut sink = |v: &[u8]| { body.extend_from_slice(v); true };
    let mut w = Writer::new(&mut sink);
    w.begin_object();
    write(&mut w);
    w.end_object();
    if !w.ok() { return Err(String::from("invalid request")); }
    let mut answer = Vec::new();
    let limits = Limits { bytes: 512 * 1024, values: 32768, ..Limits::PARAMS };
    let status = kcore::mgmt::call(provider, method, &body, limits.bytes, &mut |b| {
        if answer.try_reserve(b.len()).is_err() { return false; }
        answer.extend_from_slice(b);
        true
    });
    let v = mgmtwire::json::parse(&answer, &limits).map_err(|_| format!("{} unavailable", provider))?;
    if status != Status::Ok {
        return Err(format!("{}.{}: {}", provider, method, v.get("error").and_then(|e| e.get("message"))
            .and_then(Value::as_str).unwrap_or(status.name())));
    }
    Ok(v)
}

fn num(v: &Value, k: &str) -> Result<u64, String> {
    v.get(k).and_then(Value::as_u64).ok_or_else(|| format!("missing {}", k))
}

fn text<'a>(v: &'a Value, k: &str) -> Result<&'a str, String> {
    v.get(k).and_then(Value::as_str).ok_or_else(|| format!("missing {}", k))
}

fn record(db: &Database, prefix: &str, name: &str) -> Result<Option<Value>, String> {
    let Some(row) = db.get(&format!("{}/{}", prefix, name))? else { return Ok(None) };
    let v = mgmtwire::json::parse(text(&row, "value")?.as_bytes(), &Limits::PARAMS)
        .map_err(|_| String::from("invalid placement"))?;
    Ok(Some(v))
}

fn inventory(provider: &str, id: &str) -> Result<Value, String> {
    let v = request(provider, "inventory", |_| {})?;
    if v.get("confirmed").and_then(Value::as_bool) != Some(true) || text(&v, "group_id")? != id {
        return Err(format!("unconfirmed or different {} group", provider));
    }
    Ok(v)
}

pub struct Permit<'a> {
    pub uuid: [u8; 16],
    group: &'a str,
    revision: u64,
    epoch: u64,
    attempt: u64,
}

impl Permit<'_> {
    pub fn authorize(&self, folder: &Folder, raw: &str, spec: &mut Spec, start: bool) -> Result<(), String> {
        let db = Database::open("control", self.group)?;
        let doc = record(&db, "resources/vm", &folder.name)?.ok_or("placement gone")?;
        let me = nbsdrive::this_host()?;
        let uuid = config::uuid_text(&self.uuid);
        let marker = format!("{}{}\n", store::MANAGED, self.group);
        if !raw.starts_with(&marker) || spec.uuid != Some(self.uuid) || text(&doc, "uuid")? != uuid ||
            (start && store::fingerprint(raw) != text(&doc, "config_sha256")?) ||
            spec.force || num(&doc, "cpus")? != u64::from(spec.cpus) ||
            num(&doc, "memory_mib")?.checked_mul(1024 * 1024) != Some(spec.mem_bytes) {
            return Err(String::from("managed configuration changed"));
        }
        // Cloud images default to reboot-on-reset. The controller owns
        // the restart policy for as long as this definition is managed.
        spec.restart = false;
        spec.managed_group = codec::unhex(self.group);
        let spare = text(&doc, "host")? != me;
        let local = request("cluster", "status", |_| {})?;
        let node = num(&doc, if spare { "standby_id" } else { "node" })?;
        if text(&local, "cluster_id")? != text(&doc, "cluster")? || num(&local, "node")? != node ||
            local.get("member").and_then(Value::as_bool) != Some(true) {
            return Err(String::from("cluster member changed"));
        }
        // Slow replica recovery is not a failed boot. Inspect the resource
        // identities before spending a permit. No ownership changes yet.
        let mut proof = Vec::new();
        let moving = if start && text(&doc, "restart")? == "anywhere" {
            let prior = record(&db, "writers", &folder.name)?;
            let info = request("system", "info", |_| {})?;
            let boot = text(&info, "boot_id")?;
            let mut session = Sessions { owner: &me, boot, prior: prior.as_ref(), proofs: Vec::new() };
            // A planned move confers no authority to seize a writer,
            // even if a stale session was observed during handover.
            let fenced = if spare && db.get(&format!("relocations/{}", folder.name))?.is_none() {
                Some(text(&doc, "host")?)
            } else { None };
            let moving = portable(&doc, spec, &uuid, node, fenced, &mut session)?;
            let mut sink = |b: &[u8]| { proof.extend_from_slice(b); true };
            let mut w = Writer::new(&mut sink);
            w.begin_object();
            w.field_str("uuid", &uuid);
            w.key("disks");
            w.begin_list();
            for (fresh, previous) in session.proofs {
                w.begin_list();
                w.str(&fresh);
                if let Some(old) = previous { w.str(&old); }
                w.end_list();
            }
            w.end_list();
            w.end_object();
            if !w.ok() { return Err(String::from("invalid writer receipt")); }
            moving
        } else { None };
        let v = db.request("placement", |w| {
            if let Ok(s) = core::str::from_utf8(&proof) {
                if !s.is_empty() { w.field_str("writers", s); }
            }
            w.field_str("vm", &folder.name);
            w.field_str("action", "permit");
            w.field_uint("controller_epoch", self.epoch);
            w.field_str("uuid", &uuid);
            w.field_str("host", &me);
            w.field_uint("expected", self.revision);
            w.field_uint("attempt", self.attempt);
            w.field_bool("start", start);
        })?;
        if v.get("matched").and_then(Value::as_bool) != Some(true) || num(&v, "changed")? == 0 {
            return Err(String::from("execution permit refused"));
        }
        if let Some((id, prior)) = moving {
            let group = text(&doc, "vnet")?;
            let reply = request("vnet", "port_take", |w| {
                w.field_str("group_id", group);
                w.field_uint("node", node);
                w.field_uint("port", id);
                w.field_uint("generation", prior);
            })?;
            let generation = num(&reply, "generation")?;
            if generation <= prior { return Err(String::from("stale VNet generation")); }
            spec.managed_port = Some((id, generation));
        }
        Ok(())
    }
}

// A crash can happen between the permit and any disk attach. Carry
// exactly the currently observed attachment and the intended successor.
struct Sessions<'a> {
    owner: &'a str,
    boot: &'a str,
    prior: Option<&'a Value>,
    proofs: Vec<(String, Option<String>)>,
}

impl Sessions<'_> {
    fn verify(&mut self, volume: &Value, id: u64, uuid: &str, fenced: Option<&str>)
        -> Result<(u64, u64), String>
    {
        use sha2::{Digest, Sha256};
        let token = kcore::random::random_u64().filter(|v| *v != 0).ok_or("no session randomness")?;
        let stamp = codec::hex(&Sha256::digest(token.to_le_bytes()));
        let fresh = format!("{}:{}:{}:{}", id, self.owner, self.boot, stamp);
        let mut previous = None;
        let expected = match volume.get("writer") {
            Some(Value::Null) => nbsmeta::EXPECT_IDLE,
            Some(Value::Str(h)) if h == self.owner || Some(h.as_str()) == fenced => {
                let generation = num(volume, "generation")?;
                if generation == 0 { return Err(String::from("invalid writer generation")); }
                let actual = text(volume, "writer_stamp")?;
                let prefix = format!("{}:{}:", id, h);
                let stamps = self.prior.filter(|row| row.get("uuid").and_then(Value::as_str) == Some(uuid))
                    .and_then(|row| row.get("disks")).and_then(Value::as_list)
                    .and_then(|rows| rows.get(self.proofs.len())).and_then(Value::as_list);
                let old = stamps.unwrap_or_default().iter().filter_map(Value::as_str).find(|s| {
                    s.strip_prefix(&prefix).and_then(|rest| rest.split_once(':')).is_some_and(|(boot, tag)|
                        tag == actual && (h != self.owner || boot != self.boot))
                }).ok_or("writer does not belong to an earlier boot of this VM")?;
                previous = Some(String::from(old));
                generation
            }
            _ => return Err(String::from("unexpected NBS writer")),
        };
        self.proofs.push((fresh, previous));
        Ok((expected, token))
    }
}

/// A standby uses the old generation only for a writer on the fenced
/// primary. Every other foreign writer, missing volume or unconfirmed
/// switch binding blocks admission before a vCPU is built.
fn portable(doc: &Value, spec: &mut Spec, uuid: &str, node: u64, fenced: Option<&str>, sessions: &mut Sessions)
    -> Result<Option<(u64, u64)>, String>
{
    let volumes = doc.get("volumes").and_then(Value::as_list).ok_or("no disk inventory")?;
    let seed = doc.get("seed_sha256").and_then(Value::as_str);
    if volumes.is_empty() || volumes.len() + usize::from(seed.is_some()) != spec.disks.len() || !spec.pci.is_empty() {
        return Err(String::from("nonportable VM"));
    }
    if let Some(hash) = seed {
        let (path, ro) = spec.disks.last().ok_or("missing seed")?;
        if !*ro || !path.ends_with("/seed.iso") || store::file_version(&standby::seed(path)?) != hash {
            return Err(String::from("wrong standby seed"));
        }
    }
    inventory("nbs", text(doc, "nbs")?)?;
    for ((path, ro), prior) in spec.disks.iter().zip(volumes) {
        let name = path.strip_prefix("nbs:").ok_or("local disk")?;
        if *ro || name != text(prior, "name")? { return Err(String::from("different disk")); }
        let v = request("nbs", "volume", |w| {
            w.field_str("name", name);
            w.field_bool("confirmed", true);
        })?;
        let number = num(&v, "volume")?;
        if number != num(prior, "volume")? || text(&v, "health")? != "ok" ||
            !v.get("readers").and_then(Value::as_list).is_some_and(|r| r.is_empty()) {
            return Err(String::from("volume identity, health or readers changed"));
        }
        let (generation, token) = sessions.verify(&v, number, uuid, fenced)?;
        spec.managed_disks.push((number, generation, token));
    }
    if spec.net {
        let spare = sessions.owner != text(doc, "host")?;
        if spec.network.as_deref().and_then(config::cluster_network).is_none() {
            return Err(String::from("host-local network"));
        }
        let v = inventory("vnet", text(doc, "vnet")?)?;
        let port = v.get("ports").and_then(Value::as_list).and_then(|ports|
            ports.iter().find(|p| p.get("vm").and_then(Value::as_str) == Some(uuid))).ok_or("missing port")?;
        let old = doc.get("port").ok_or("missing port identity")?;
        let owner = num(port, "node")?;
        let generation = num(port, "generation")?;
        let prior = num(old, "generation")?;
        let id = num(old, "id")?;
        if num(port, "id")? != id || num(port, "vni")? != num(old, "vni")? ||
            generation < prior || (owner != node && !(spare && owner == num(doc, "node")? && generation == prior)) {
            return Err(String::from("VNet handover unconfirmed"));
        }
        if owner != node { return Ok(Some((id, prior))); }
        if spare && generation <= prior { return Err(String::from("stale VNet generation")); }
        spec.managed_port = Some((id, generation));
    } else if doc.get("port").is_some() { return Err(String::from("missing network")); }
    Ok(None)
}

/// The immutable marker travels with vm.toml. A probe cannot open an
/// incoming VM. Both ends of a real transfer must see the same RDB ticket.
pub fn migration(name: &str, raw: &str, spec: &mut Spec, from: &str, to: &str,
                 probe: bool, transfer: Option<u64>) -> Result<(), String> {
    let Some(rest) = raw.strip_prefix(store::MANAGED) else {
        return if transfer.is_none() { Ok(()) } else { Err(String::from("missing managed VM marker")) };
    };
    let (group, _) = rest.split_once('\n').ok_or("bad managed VM marker")?;
    let db = Database::open("control", group)?;
    let doc = record(&db, "resources/vm", name)?.ok_or("missing managed placement")?;
    let uuid = config::uuid_text(&spec.uuid.ok_or("missing managed UUID")?);
    if text(&doc, "cluster")? != codec::hex(&db.registry.id) ||
        text(&doc, "uuid")? != uuid || text(&doc, "host")? != from ||
        !db.registry.contains(from, num(&doc, "node")?) || text(&doc, "restart")? == "anywhere" ||
        text(&doc, "config_sha256")? != store::fingerprint(raw) {
        return Err(String::from("placement does not allow this managed migration"));
    }
    if !probe {
        let next = record(&db, "moving", name)?.ok_or("missing migration ticket")?;
        if transfer != Some(num(&next, "last_move")?) || text(&next, "host")? != to ||
            text(&next, "uuid")? != uuid || !db.registry.contains(to, num(&next, "node")?) ||
            text(&next, "config_sha256")? != store::fingerprint(raw) {
            return Err(String::from("different migration ticket or target"));
        }
    }
    spec.managed_group = Some(codec::unhex(group).ok_or("invalid control UUID")?);
    spec.restart = false;
    Ok(())
}

pub fn register(state: Arc<State>) -> Result<Provider, Status> {
    Provider::register("vmctl", &METHODS, include_str!("vmctl.descriptor.json"), move |m, data, call| {
        if m == "seed_digest" {
            let check = || -> Result<String, String> {
                let v = mgmtwire::json::parse(data, &Limits::PARAMS).map_err(|_| "invalid request")?;
                let mut p = Params::new(&v).map_err(|e| e.why)?;
                let name = p.str("name", store::NAME_MAX).map_err(|e| e.why)?;
                let uuid = config::uuid(p.str("uuid", 36).map_err(|e| e.why)?).ok_or("bad VM UUID")?;
                p.finish().map_err(|e| e.why)?;
                let folder = store::folder_of(&state.vms_root, name)?;
                let cfg = store::load(&folder)?;
                if cfg.options.uuid != Some(uuid) || !cfg.options.disks.last()
                    .is_some_and(|(path, ro)| *ro && path == crate::cloud::SEED) {
                    return Err(String::from("missing seed or wrong VM"));
                }
                let file = store::join(&folder.path, crate::cloud::SEED).ok_or("no seed path")?;
                Ok(store::file_version(&standby::seed(&file)?))
            };
            return match check() {
                Ok(hash) => provider::answer(call, |w| {
                    w.begin_object(); w.field_str("seed_sha256",&hash); w.end_object();
                }),
                Err(why) => provider::refuse(call, Status::Conflict, &why, None),
            };
        }
        if m == "control" {
            let route = || -> Result<(String, Database), String> {
                let v = mgmtwire::json::parse(data, &Limits::PARAMS).map_err(|_| "invalid request")?;
                let mut p = Params::new(&v).map_err(|e| e.why)?;
                let id = p.str("group_id", 32).map_err(|e| e.why)?;
                p.finish().map_err(|e| e.why)?;
                Ok((String::from(id), Database::open("control", id)?))
            };
            return match route() {
                Ok((id, db)) => provider::answer(call, |w| {
                    w.begin_object();
                    w.field_str("group_id", &id);
                    w.field_str("cluster_id", &codec::hex(&db.registry.id));
                    w.field_uint("node", db.registry.node);
                    w.field_str("via", &db.host);
                    w.field_uint("member", db.member);
                    w.end_object();
                }),
                Err(why) => provider::refuse(call, Status::Conflict, &why, None),
            };
        }
        if matches!(m, "settings_check" | "settings_apply") {
            return provider::settings(&state, data, m == "settings_apply", call);
        }
        if matches!(m, "forward_check" | "forward_apply") {
            return provider::guarded_forward(&state, data, m == "forward_apply", call);
        }
        if matches!(m, "submit" | "receipt") {
            return crate::receipt::action(&state, m, data, call);
        }
        match handle(&state, m, data, call) {
            Ok(id) => provider::answer(call, |w| {
                w.begin_object();
                w.field_uint("id", u64::from(id));
                w.end_object();
            }),
            Err(why) => provider::refuse(call, Status::Conflict, &why, None),
        }
    })
}

fn handle(state: &State, method: &str, data: &[u8], call: &mut Call) -> Result<u32, String> {
    let doc = mgmtwire::json::parse(data, &Limits::PARAMS).map_err(|_| String::from("invalid parameters"))?;
    let invalid = |e: mgmtwire::Invalid| format!("{} {}", e.field, e.why);
    let mut p = Params::new(&doc).map_err(invalid)?;
    let name = p.str("name", store::NAME_MAX).map_err(invalid)?;
    let group = p.str("group_id", 32).map_err(invalid)?;
    let uuid = config::uuid(p.str("uuid", 36).map_err(invalid)?).ok_or("bad VM UUID")?;
    if !store::valid_name(name) || codec::unhex::<16>(group).is_none() { return Err(String::from("invalid identity")); }
    if method == "standby_prepare" {
        let expected = p.uint("expected", 1, u64::MAX).map_err(invalid)?;
        p.finish().map_err(invalid)?;
        return standby::prepare(state, name, group, uuid, expected);
    }
    let folder = store::folder_of(&state.vms_root, name)?;
    if method == "settle" {
        let expected = p.uint("expected", 1, u64::MAX).map_err(invalid)?;
        let transfer = p.uint("move_id", 1, u64::MAX).map_err(invalid)?;
        p.finish().map_err(invalid)?;
        // The source holds this slot until handover, or until it resumes
        // after abort. A delayed job must revalidate its ticket under it.
        let taken = state.vms.take_for_state(name, crate::vms::Held::Check)?;
        let (raw, cfg) = store::load_text(&folder)?;
        let db = Database::open("control", group)?;
        let next = record(&db, "moving", name)?.ok_or("no migration to settle")?;
        if taken.name != name || taken.folder != folder.path || cfg.options.uuid != Some(uuid) ||
            !raw.starts_with(&format!("{}{}\n", store::MANAGED, group)) ||
            text(&next, "config_sha256")? != store::fingerprint(&raw) ||
            text(&next, "cluster")? != codec::hex(&db.registry.id) {
            return Err(String::from("migration owner or configuration changed"));
        }
        db.request("placement", |w| {
            w.field_str("vm", name);
            w.field_str("action", "settle");
            w.field_str("uuid", &config::uuid_text(&uuid));
            w.field_str("host", &db.registry.name);
            w.field_uint("node", db.registry.node);
            w.field_uint("expected", expected);
            w.field_uint("move_id", transfer);
        })?;
        return Ok(taken.id);
    }
    if method != "power" {
        let revision = p.opt_uint("expected", 1, u64::MAX).map_err(invalid)?;
        p.finish().map_err(invalid)?;
        let _hold = state.vms.reserve(name, if method == "bind" { "bound" } else { "released" })?;
        let seal = method != "unbind";
        let db = Database::open("control", group)?;
        let spec = record(&db, "resources/vm", name)?;
        if seal {
            let v = spec.as_ref().ok_or("missing placement")?;
            let me = nbsdrive::this_host()?;
            if text(v, "uuid")? != config::uuid_text(&uuid) ||
                !(text(v, "host")? == me || v.get("standby").and_then(Value::as_str) == Some(&me)) {
                return Err(String::from("not assigned to this VM"));
            }
        } else {
            if spec.is_some() { return Err(String::from("placement still active")); }
            let release = record(&db, "released", name)?.ok_or("missing release receipt")?;
            let local = request("cluster", "status", |_| {})?;
            if text(&release, "uuid")? != config::uuid_text(&uuid) ||
                text(&release, "host")? != nbsdrive::this_host()? ||
                text(&local, "cluster_id")? != text(&release, "cluster")? ||
                num(&local, "node")? != num(&release, "node")? {
                return Err(String::from("not the released owner"));
            }
        }
        if seal && revision.is_none() { return Err(String::from("missing binding revision")); }
        if method != "quiesce" {
            let digest = spec.as_ref().map(|v| text(v, "config_sha256")).transpose()?;
            store::bind(&state.vms, &folder, uuid, group, digest)?;
        } else {
            let (raw, cfg) = store::load_text(&folder)?;
            // An interrupted adoption can still be released before its
            // first bind. A previously acknowledged seal may not disappear.
            let marker = format!("{}{}\n", store::MANAGED, group);
            if cfg.options.uuid != Some(uuid) || (!raw.starts_with(&marker) &&
                (raw.starts_with(store::MANAGED) ||
                 db.get(&format!("bindings/{}/{}", name, nbsdrive::this_host()?))?.is_some())) {
                return Err(String::from("wrong VM identity or missing binding"));
            }
        }
        {
            let rev = revision.unwrap_or(0);
            let me = nbsdrive::this_host()?;
            db.request("placement", |w| {
                w.field_str("action", if !seal { "unbound" } else if method == "quiesce" { "quiesce" } else { "bound" });
                w.field_str("vm", name);
                w.field_str("uuid", &config::uuid_text(&uuid));
                w.field_str("host", &me);
                w.field_uint("expected", rev);
            })?;
        }
        return Ok(0);
    }
    let start = p.bool("start").map_err(invalid)?;
    let permit = Permit { uuid, group,
        revision: p.uint("expected", 1, u64::MAX).map_err(invalid)?,
        epoch: p.uint("controller_epoch", 1, u64::MAX).map_err(invalid)?,
        attempt: p.uint("attempt", 0, u64::MAX).map_err(invalid)? };
    p.finish().map_err(invalid)?;
    if start {
        // A powered-off guest may still occupy a completed list slot.
        // Reap only that stopped instance and never a replacement.
        if let Some((id, false)) = state.vms.status_of(name) {
            if state.vms.instance(name, uuid) != Some(id) { return Err(String::from("stale VM slot")); }
            state.vms.stop_vm(&format!("{}", id), 0, &state.forwards, &|| false, &|| false)?;
        }
        state.vms.managed(&state.machine, &state.cores, &state.forwards, folder, &permit, &mut String::new())
    } else {
        let id = state.vms.instance(name, uuid).ok_or("instance changed")?;
        let (raw, c) = store::load_text(&folder)?;
        permit.authorize(&folder, &raw, &mut store::options_checked(&folder, &c)?, false)?;
        state.vms.stop_vm(&format!("{}", id), crate::vms::STOP_DEFAULT_S, &state.forwards,
                          &|| false, &|| call.cancelled()).map(|r| r.id)
    }
}
