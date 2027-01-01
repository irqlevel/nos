//! NBS as hv asks it (N10d3): through the management bus, as the host API
//! and the panel ask it -- nbs-mds is a module of its own, and a module
//! reaches another's only so. Its `nbs` provider's `volume`, and its
//! `volume_create`, `volume_resize`, `volume_freeze`, `volume_clone_fresh`,
//! `volume_snapshot`, `volume_state` and guarded `image_import`: a refusal said back as the
//! provider says it.

use alloc::string::String;
use alloc::vec::Vec;

use kcore::mgmt::{Status, Writer};
use mgmtwire::Value;

/// The most of an answer taken: a volume's, with the hosts of its replicas.
const ANSWER_MAX: usize = 16 * 1024;
const MIB: u64 = 1024 * 1024;

/// What a volume is, as the provider says it.
pub struct Volume {
    pub size: u64,
    /// `volume`, `image` or `snapshot`.
    pub kind: String,
    /// Its own host: the one it was made on, or for.
    pub host: String,
}

/// The provider's `method` called with the parameters `params` writes: its
/// answer, or why not -- its message where it gives one.
fn call(method: &str, params: &dyn Fn(&mut Writer)) -> Result<Value, (Status, String)> {
    let mut text = Vec::new();
    let written = {
        let mut sink = |b: &[u8]| {
            text.extend_from_slice(b);
            true
        };
        let mut w = Writer::new(&mut sink);
        params(&mut w);
        w.ok()
    };
    if !written {
        return Err((Status::Busy, String::from("out of memory")));
    }
    let mut answer = Vec::new();
    let status = kcore::mgmt::call("nbs", method, &text, ANSWER_MAX, &mut |b: &[u8]| {
        answer.extend_from_slice(b);
        true
    });
    let value = mgmtwire::json::parse(&answer, &mgmtwire::Limits::PARAMS).ok();
    match status {
        Status::Ok => value.ok_or_else(|| (Status::Failed, alloc::format!("nbs {}: its answer is no JSON", method))),
        Status::NoProvider => Err((status, String::from("no NBS on this host -- `insmod /nbs-mds.ko` first"))),
        s => {
            let said = value.as_ref().and_then(|v| v.get("error")).and_then(|e| e.get("message"))
                .and_then(|m| m.as_str()).map(String::from);
            Err((s, said.unwrap_or_else(|| alloc::format!("nbs {}: {:?}", method, s))))
        }
    }
}

/// A volume's number, as the provider answers a change.
fn number(v: Value) -> Result<u32, String> {
    v.get("volume").and_then(|n| n.as_u64()).and_then(|n| u32::try_from(n).ok())
        .ok_or_else(|| String::from("nbs: an answer with no volume's number"))
}

/// Why not, said of volume `name`: what the provider says of a name, or
/// of what is done to one, does not say whose.
fn of(name: &str, why: String) -> String {
    alloc::format!("nbs:{}: {}", name, why)
}

/// Volume `name`, where there is one.
pub fn volume(name: &str) -> Result<Option<Volume>, String> {
    match call("volume", &|w| {
        w.begin_object();
        w.field_str("name", name);
        w.end_object();
    }) {
        Ok(v) => {
            let size = v.get("size").and_then(|n| n.as_u64()).unwrap_or(0);
            let kind = v.get("kind").and_then(|k| k.as_str()).unwrap_or("volume");
            let host = v.get("host").and_then(|h| h.as_str()).unwrap_or("");
            Ok(Some(Volume { size, kind: String::from(kind), host: String::from(host) }))
        }
        Err((Status::NotFound, _)) => Ok(None),
        Err((_, why)) => Err(of(name, why)),
    }
}

/// Volume `name` made of `bytes` -- whole MiB, rounded up -- its own host
/// this one: its number.
pub fn begin_import(name: &str, bytes: u64, group: Option<&str>) -> Result<(u32, String), String> {
    let v = call("image_import", &|w| {
        w.begin_object();
        w.field_str("name", name);
        if let Some(g) = group { w.field_str("group_id", g); }
        w.field_uint("size_mib", bytes.div_ceil(MIB));
        w.end_object();
    }).map_err(|(_, why)| of(name, why))?;
    let group = String::from(v.get("group_id").and_then(Value::as_str).ok_or("missing group ID")?);
    Ok((number(v)?, group))
}

/// Volume `name` grown to `bytes`, whole MiB rounded up.
pub fn resize(name: &str, bytes: u64) -> Result<u32, String> {
    let size_mib = bytes.div_ceil(MIB);
    number(call("volume_resize", &|w| {
        w.begin_object();
        w.field_str("name", name);
        w.field_uint("size_mib", size_mib);
        w.end_object();
    }).map_err(|(_, why)| of(name, why))?)
}

/// Finish an import, or conditionally discard an owned writable volume.
/// Raft compares the group and volume number before applying either action.
pub fn finish_import(name: &str, group: &str, id: u32, freeze: bool) -> Result<u32, String> {
    number(call("image_import", &|w| {
        w.begin_object();
        w.field_str("group_id", group);
        w.field_uint("volume", u64::from(id));
        w.field_bool("freeze", freeze);
        w.field_str("name", name);
        w.end_object();
    }).map_err(|(_, why)| of(name, why))?)
}

/// A committed, exclusive clone. A later disk can have the same name.
pub struct Root {
    pub name: String,
    pub group: String,
    pub id: u32,
    pub seed: bool,
}

impl Root {
    /// Only this VM's newly allocated, writable first disk is disposable.
    /// The record lives inside vm.toml and travels with a moved VM.
    pub fn record(&self, uuid: &[u8; 16]) -> String {
        alloc::format!("# nos-nbs-root {} {} {} {} {}\n", crate::config::uuid_text(uuid), self.group, self.id, self.name,
                       if self.seed { "seed" } else { "none" })
    }

    pub fn owned(text: &str, uuid: Option<[u8; 16]>, disks: &[(String, bool)]) -> Option<Self> {
        let line = text.lines().next()?.strip_prefix("# nos-nbs-root ")?;
        let mut words = line.split_ascii_whitespace();
        let owner = crate::config::uuid(words.next()?)?;
        let group = words.next()?;
        let id = words.next()?.parse::<u32>().ok()?;
        let name = words.next()?;
        let seed = match words.next()? { "seed" => true, "none" => false, _ => return None };
        let (disk, ro) = disks.first()?;
        if uuid != Some(owner) || id == 0 || !nbsmeta::valid_volume(name) || group.len() != 32
            || !group.bytes().all(|b| b.is_ascii_hexdigit()) || words.next().is_some()
            || *ro || disk.strip_prefix("nbs:") != Some(name) {
            return None;
        }
        Some(Self { name: String::from(name), group: String::from(group), id, seed })
    }

    /// The same conditional discard as an abandoned image import. Raft
    /// checks the group, numeric ID, writable kind and absence of readers
    /// and writers together. Never retry by name after a lost response.
    pub fn discard(&self) -> Result<(), String> {
        let status = call("volume_state", &|w| {
            w.begin_object();
            w.field_str("name", &self.name);
            w.end_object();
        }).map_err(|(_, why)| of(&self.name, why))?;
        if status.get("confirmed").and_then(Value::as_bool) != Some(true)
            || status.get("group_id").and_then(Value::as_str) != Some(self.group.as_str()) {
            return Err(of(&self.name, String::from("storage group changed")));
        }
        match status.get("volume") {
            Some(Value::Null) => return Ok(()), // a retry after the disk was removed
            Some(v) if v.get("volume").and_then(Value::as_u64) == Some(u64::from(self.id))
                && v.get("kind").and_then(Value::as_str) == Some("volume") => {}
            _ => return Err(of(&self.name, String::from("disk replaced or frozen, use --preserve-disks"))),
        }
        if finish_import(&self.name, &self.group, self.id, false)? != self.id {
            return Err(of(&self.name, String::from("unexpected disk number")));
        }
        Ok(())
    }
}

pub fn clone(from: &str, name: &str, seed: bool) -> Result<Root, String> {
    let v = call("volume_clone_fresh", &|w| {
        w.begin_object();
        w.field_str("from", from);
        w.field_str("name", name);
        w.end_object();
    }).map_err(|(_, why)| alloc::format!("nbs:{} of nbs:{}: {}", name, from, why))?;
    let group = String::from(v.get("group_id").and_then(Value::as_str).ok_or("missing group ID")?);
    Ok(Root { name: String::from(name), group, id: number(v)?, seed })
}

/// Snapshot `name` of volume `volume` taken: of one with no writer as it
/// is, of one attached only on its writer's host -- which pauses the
/// writer's session for it, a guest's disk among them -- elsewhere refused,
/// naming that host. Its number.
pub fn snapshot(volume: &str, name: &str) -> Result<u32, String> {
    number(call("volume_snapshot", &|w| {
        w.begin_object();
        w.field_str("volume", volume);
        w.field_str("name", name);
        w.end_object();
    }).map_err(|(_, why)| alloc::format!("nbs:{} of nbs:{}: {}", name, volume, why))?)
}
