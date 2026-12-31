//! Optional on-node control service. A configured replica maintains the
//! controller lease. Compute agents pull committed decisions for this
//! host only. hv spends the exact lease, decision and attempt in Raft
//! before touching a guest. Fencing and ownership transfers stay explicit.
#![no_std]
#![forbid(unsafe_code)]

extern crate alloc;

mod scheduler;

use alloc::{boxed::Box, format, string::String, sync::Arc, vec::Vec};
use kcore::{error::Error, fs, mgmt::{self, Kind, Method, Provider, Status}, sync::Mutex, task};
use mgmtwire::{Limits, Params, Value};
use rdbclient::{Database, local, number, object, text};

const CONFIG: &str = "/etc/control.group";
const LEASE: &str = "nosctl-controller";
const METHODS: [Method; 4] = [
    Method { name: "status", kind: Kind::Read },
    Method { name: "schedule", kind: Kind::Read },
    Method { name: "enable", kind: Kind::Action },
    Method { name: "disable", kind: Kind::Action },
];

#[derive(Default)]
struct State {
    group: Option<String>,
    epoch: u64,
    proposals: u64,
    checks: u64,
    blocked: u64,
    error: String,
    via: String,
}

type Shared = Arc<Mutex<State>>;

struct Module {
    provider: Option<Provider>,
    tasks: Vec<task::TaskHandle>,
}

impl kmod::Module for Module {}
impl Drop for Module {
    fn drop(&mut self) {
        drop(self.provider.take());
        for t in &self.tasks { t.request_stop(); }
        self.tasks.clear();
    }
}

fn read_group() -> Result<Option<String>, Error> {
    match fs::read(CONFIG, 32) {
        Ok(b) if b == b"off" => Ok(None),
        Ok(b) => {
            let s = core::str::from_utf8(&b).map_err(|_| Error::InvalidValue)?;
            let id = codec::unhex::<16>(s).ok_or(Error::InvalidValue)?;
            Ok(Some(codec::hex(&id)))
        }
        Err(Error::NotFound) => Ok(None),
        Err(e) => Err(e),
    }
}

fn init() -> Result<Box<dyn kmod::Module>, Error> {
    let state = Arc::new(Mutex::new(State { group: read_group()?, ..State::default() }).ok_or(Error::NoMemory)?);
    let mut m = Module { provider: None, tasks: Vec::new() };
    m.tasks.push(scheduler::serve()?);
    m.tasks.push(task::spawn_with("control/lease", state.clone(), election).ok_or(Error::NoMemory)?);
    m.tasks.push(task::spawn_with("control/agent", state.clone(), agent).ok_or(Error::NoMemory)?);
    m.provider = Some(Provider::register("control", &METHODS, include_str!("control.descriptor.json"),
        move |method, data, call| {
            match handle(&state, method, data) {
                Ok(bytes) => if call.reply(&bytes) { Status::Ok } else { Status::TooLarge },
                Err(why) => {
                    call.json(|w| Status::Conflict.write_error(w, &why, None));
                    Status::Conflict
                }
            }
        }).map_err(|_| Error::Busy)?);
    Ok(Box::new(m))
}

fn handle(state: &Shared, method: &str, data: &[u8]) -> Result<Vec<u8>, String> {
    let doc = if data.is_empty() { Value::Null } else {
        mgmtwire::json::parse(data, &Limits::PARAMS).map_err(|_| "invalid control request")?
    };
    let mut p = Params::new(&doc).map_err(|e| e.why)?;
    if method == "schedule" { return scheduler::rank(p); }
    if method == "status" {
        p.finish().map_err(|e| e.why)?;
    } else {
        let group = p.str("group_id", 32).map_err(|e| e.why)?;
        p.finish().map_err(|e| e.why)?;
        let enable = method == "enable";
        if enable { Database::open("control", group)?; }
        let mut s = state.lock();
        if s.group.as_ref().is_some_and(|id| id != group) { return Err(String::from("control UUID changed")); }
        if enable != s.group.is_some() {
            fs::write(CONFIG, if enable { group.as_bytes() } else { b"off" }).map_err(|e| format!("control settings: {}", e))?;
            *s = State { group: enable.then(|| String::from(group)), ..State::default() };
        }
    }
    let s = state.lock();
    object(|w| {
        w.field_bool("enabled", s.group.is_some());
        if let Some(id) = &s.group { w.field_str("group_id", id); }
        w.field_uint("controller_epoch", s.epoch);
        w.field_str("via", &s.via);
        w.field_uint("checks", s.checks);
        w.field_uint("submitted", s.proposals);
        w.field_uint("blocked", s.blocked);
        if !s.error.is_empty() { w.field_str("last_error", &s.error); }
    })
}

fn pause(ticks: u32) {
    for _ in 0..ticks {
        if task::stopping() { break; }
        task::sleep_ms(100);
    }
}

fn lease(group: &str, owner: &str, action: &str, revision: u64) -> Result<Value, String> {
    local("rdb", "lease", |w| {
        w.field_str("name", "control");
        w.field_str("group_id", group);
        w.field_str("action", action);
        w.field_str("owner", owner);
        w.field_str("lease", LEASE);
        if revision != 0 { w.field_uint("expected", revision); }
        if action != "revoke" { w.field_uint("ttl", 30); }
    })
}

// Only hosts with a local replica contend. A failed or delayed renewal
// never authorizes an agent. Its next permit must match the committed epoch.
fn election(state: Shared) {
    let mut held: Option<(String, String, u64)> = None;
    loop {
        let group = state.lock().group.clone();
        if task::stopping() || held.as_ref().is_some_and(|(id, _, _)| Some(id) != group.as_ref()) {
            if let Some((id, owner, rev)) = held.take() { let _ = lease(&id, &owner, "revoke", rev); }
            if task::stopping() { break; }
        }
        let Some(id) = group else { pause(5); continue };
        let (owner, rev) = if let Some((_, name, rev)) = held.take() {
            (name, rev)
        } else {
            let Some(random) = kcore::random::random_u64() else { pause(10); continue };
            (format!("kernel-{:016x}", random), 0)
        };
        let result = lease(&id, &owner, if rev == 0 { "grant" } else { "renew" }, rev);
        if let Ok(v) = result {
            if let (Ok(epoch), Ok(next)) = (number(&v,"epoch"), number(&v,"revision")) {
                if epoch != 0 && next != 0 && v.get("matched").and_then(Value::as_bool) == Some(true) {
                    held = Some((id.clone(), owner, next));
                }
            }
        }
        for _ in 0..if held.is_some() { 90 } else { 30 } {
            if task::stopping() || state.lock().group.as_ref() != Some(&id) { break; }
            task::sleep_ms(100);
        }
    }
}

fn process(db: &Database, group: &str, state: &Shared, row: &Value, epoch: u64) -> Result<(), String> {
    let spec = mgmtwire::json::parse(text(row,"value")?.as_bytes(), &Limits::PARAMS).map_err(|_| "invalid VM spec")?;
    let me = &db.registry.name;
    if text(&spec,"host")? != me && spec.get("standby").and_then(Value::as_str) != Some(me) { return Ok(()); }
    let name = text(&spec,"name")?;
    let uuid = text(&spec,"uuid")?;
    let desired = db.get(&format!("desired/{}", name))?.ok_or("missing power decision")?;
    let want = text(&desired,"value")?;
    let standby = want.starts_with("standby-");
    if text(&spec, if standby { "standby" } else { "host" })? != me { return Ok(()); }
    if want == "fencing" { return Err(String::from("waiting for external power interlock")); }
    if number(&desired,"created")? != number(row,"created")?
        || text(&spec,"cluster")? != codec::hex(&db.registry.id)
        || number(&spec, if standby { "standby_id" } else { "node" })? != db.registry.node {
        return Err(String::from("changed placement or registry incarnation"));
    }
    let start = match want {
        "running" | "standby-running" => true,
        "stopped" | "standby-stopped" => false,
        _ => return Err(String::from("invalid power decision")),
    };
    let live = local("vm", "get", |w| w.field_str("name", name))?;
    let vm = live.get("vm").ok_or("missing VM")?;
    if text(vm,"uuid")? != uuid { return Err(String::from("different guest UUID")); }
    match (start, text(vm,"state")?) {
        (true,"running") | (false,"off") => return Ok(()),
        (true,"off" | "stopped") | (false,"running" | "stopped") => {}
        _ => return Err(String::from("power transition in progress")),
    }
    let expected = number(&desired,"modified")?;
    let mut attempt = 0;
    if let Some(e) = db.get(&format!("attempts/{}", name))? {
        attempt = number(&e,"modified")?;
        let limit = if start && text(&spec,"restart")? == "never" { 1 } else { 5 };
        if attempt > expected && text(&e,"value")?.parse::<u64>().map_err(|_| "bad attempt count")? >= limit {
            return Err(format!("{} exhausted its attempt budget", name));
        }
    }
    let params = object(|w| {
        w.field_str("name", name);
        w.field_str("uuid", uuid);
        w.field_str("group_id", group);
        w.field_bool("start", start);
        w.field_uint("expected", expected);
        w.field_uint("controller_epoch", epoch);
        w.field_uint("attempt", attempt);
    })?;
    let mut s = state.lock();
    if s.group.as_deref() != Some(group) || task::stopping() { return Err(String::from("controller disabled")); }
    mgmt::job_start("vmctl", "power", &params).map_err(|e| format!("power admission: {}", e.name()))?;
    s.proposals += 1;
    Ok(())
}

fn pass(group: &str, state: &Shared, cursor: &mut String) -> Result<(), String> {
    let db = Database::open("control", group)?;
    let lease = db.get("leases/nosctl-controller")?.ok_or("no elected controller")?;
    if !text(&lease,"value")?.starts_with("kernel-") {
        return Err(String::from("external controller owns the lease"));
    }
    let epoch = number(&lease,"created")?;
    let page = db.request("scan", |w| {
        w.field_str("prefix", "resources/vm/");
        if !cursor.is_empty() { w.field_str("after", cursor); }
        w.field_uint("limit", 16);
    })?;
    let rows = page.get("entries").and_then(Value::as_list).ok_or("invalid placement page")?;
    let mut blocked = 0;
    let mut last = String::new();
    for row in rows {
        if task::stopping() { break; }
        if let Err(why) = process(&db, group, state, row, epoch) {
            blocked += 1;
            last = why;
        }
    }
    cursor.clear();
    if page.get("more").and_then(Value::as_bool) == Some(true) {
        cursor.push_str(text(rows.last().ok_or("missing cursor")?, "key")?);
    }
    let mut s = state.lock();
    if s.group.as_deref() == Some(group) {
        s.epoch = epoch;
        s.checks += rows.len() as u64;
        s.blocked = blocked;
        s.error = last;
        s.via = db.host;
    }
    Ok(())
}

fn agent(state: Shared) {
    let mut cursor = String::new();
    while !task::stopping() {
        let group = state.lock().group.clone();
        if let Some(id) = group {
            if let Err(why) = pass(&id, &state, &mut cursor) {
                let mut s = state.lock();
                if s.group.as_ref() == Some(&id) { s.error = why; s.epoch = 0; }
                cursor.clear();
            }
            pause(25);
        } else { cursor.clear(); pause(5); }
    }
}

kmod::module!(name: "control", init: init);
