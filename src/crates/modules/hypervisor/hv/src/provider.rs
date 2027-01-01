//! The `vm` provider on the management bus: hv's VMs as the host API, the
//! management panel and `mgmt` reach them -- each a folder of the VMs'
//! folder, known by its name -- and the switch they are on. What it does is
//! what the commands do, through the same functions: a start is
//! `Vms::start_from`, a clone `clone::clone`, a create `cloud::create`; what
//! a command prints, a job keeps as its log, and what a command's caller
//! reads in its lines, a caller here reads in the answer.
//!
//! - reads: `list` (every VM: its folder's, and those on the list without
//!   one), `get`, `host`, `networks`, `local_images` (the files in
//!   `/images`), `config_get`, `console_read` (a page of the console, its
//!   control sequences taken out), `disks`, `disk_io` (each disk's counters
//!   since the guest's boot, and when they were read: a client makes its
//!   rates of two), `forwards`;
//! - actions: `config_set` (a vm.toml checked as a start checks it, the old
//!   one kept as vm.toml.prev), `forward_add` and `forward_del` (kept in its
//!   vm.toml, and made or taken away now if it runs), `console_write`,
//!   `disk_add`, `disk_grow`, `snapshot` (of a disk of the VM's that is a
//!   volume of NBS's, as `nbs volume snapshot` takes one: a running guest's
//!   session paused for it);
//! - jobs: `start`, `stop`, `restart`, `create` (a Linux or prepared Windows
//!   image by its URL or a file in `/images`, or an image of NBS's -- an
//!   image or a snapshot -- by its name: Linux's user-data of the caller's
//!   own if given -- a job, which only an admin starts -- a port of the
//!   switch of its own, nos's ports forwarded, `protected`, and started once
//!   made, as the call asks), `clone`,
//!   `delete`, `image` (an image of NBS's made of a URL's or a file's, as
//!   `hv image` makes one), `migrate` (a running VM moved to another host of
//!   the cluster's, as `hv migrate` moves it: its progress the memory sent, a
//!   cancel before its last round's end leaving it running here as it was).
//!   Each says as it goes what the command
//!   would, its progress and whether it is stopped; a cancel -- or the
//!   module's going -- stops a download, a conversion and a copy where they
//!   are, what they made taken away. A stop's cancel stops its wait for the
//!   guest to turn itself off and leaves the guest as it is, its power button
//!   pressed; the module's going stops the guest where it is.
//!
//! A VM whose vm.toml says `protected` -- or whose vm.toml cannot be read,
//! which may say so -- is stopped, restarted and deleted only when the call
//! says `force`: the management panel's own VM has it. x86-64 alone, where
//! the guests are.

use alloc::string::String;
use alloc::vec::Vec;
use core::fmt::{self, Write};
use core::sync::atomic::{AtomicBool, Ordering};

use kcore::consts::NS_PER_MS;
use kcore::mgmt::{Call, Kind, Method, Provider, Status, Writer};
use mgmtwire::{Invalid, Params, Value};

use crate::capacity;
use crate::cloud;
use crate::config::{self, Options};
use crate::firewalls::Refused;
use crate::forward;
use crate::net;
use crate::store::{self, Folder};
use crate::vms::Listed;
use crate::work::{self, Work};
use crate::State;

const DESCRIPTOR: &str = include_str!("vm.descriptor.json");

const METHODS: [Method; 35] = [
    Method { name: "drain", kind: Kind::Action },
    Method { name: "migrate_check", kind: Kind::Read },
    Method { name: "list", kind: Kind::Read },
    Method { name: "get", kind: Kind::Read },
    Method { name: "host", kind: Kind::Read },
    Method { name: "cpu_models", kind: Kind::Read },
    Method { name: "capacity", kind: Kind::Read },
    Method { name: "networks", kind: Kind::Read },
    Method { name: "local_images", kind: Kind::Read },
    Method { name: "config_get", kind: Kind::Read },
    Method { name: "console_read", kind: Kind::Read },
    Method { name: "disks", kind: Kind::Read },
    Method { name: "disk_io", kind: Kind::Read },
    Method { name: "devices", kind: Kind::Read },
    Method { name: "pci", kind: Kind::Read },
    Method { name: "forwards", kind: Kind::Read },
    Method { name: "config_set", kind: Kind::Action },
    Method { name: "forward_add", kind: Kind::Action },
    Method { name: "forward_del", kind: Kind::Action },
    Method { name: "console_write", kind: Kind::Action },
    Method { name: "disk_add", kind: Kind::Action },
    Method { name: "disk_grow", kind: Kind::Action },
    Method { name: "disk_attach", kind: Kind::Action },
    Method { name: "disk_detach", kind: Kind::Action },
    Method { name: "pci_attach", kind: Kind::Action },
    Method { name: "pci_detach", kind: Kind::Action },
    Method { name: "snapshot", kind: Kind::Action },
    Method { name: "start", kind: Kind::Job },
    Method { name: "stop", kind: Kind::Job },
    Method { name: "restart", kind: Kind::Job },
    Method { name: "create", kind: Kind::Job },
    Method { name: "clone", kind: Kind::Job },
    Method { name: "delete", kind: Kind::Job },
    Method { name: "image", kind: Kind::Job },
    Method { name: "migrate", kind: Kind::Job },
];

/// The longest public address as a person writes one, `a.b.c.d`.
const PUBLIC_MAX: usize = 15;

/// What a page of the console is, by default and at most.
const CONSOLE_PAGE: u64 = 16 * 1024;
const CONSOLE_PAGE_MAX: u64 = 64 * 1024;
/// What is typed at a console at once, at most: what a VM queues.
const TYPE_MAX: usize = 4096;
/// The longest URL an image is fetched by, and a disk's file's name.
const URL_MAX: usize = 2047;
/// The longest name of an image of NBS's: a volume's (nbsmeta's
/// `VOLUME_NAME_MAX`).
const IMAGE_MAX: usize = 63;
const FILE_MAX: usize = 64;
/// The longest line of a job's log: what the bus keeps of one.
const LINE_MAX: usize = 240;
const MIB: u64 = 1024 * 1024;

/// The provider registered, its calls answered from `state` -- until it is
/// dropped, which waits out every call and job of it.
pub fn register(state: alloc::sync::Arc<State>) -> Result<Provider, Status> {
    Provider::register("vm", &METHODS, DESCRIPTOR, move |method, params, call| provide(&state, method, params, call))
}

/* ---- answering ---- */

pub(crate) fn refuse(call: &mut Call, status: Status, message: &str, field: Option<&str>) -> Status {
    call.json(|w| status.write_error(w, message, field));
    status
}

pub(crate) fn invalid(call: &mut Call, e: Invalid) -> Status {
    refuse(call, Status::Invalid, e.why, Some(e.field))
}

/// The answer `write` makes: Ok, or TooLarge where the caller took less.
pub(crate) fn answer(call: &mut Call, write: impl FnOnce(&mut Writer)) -> Status {
    if call.json(write) { Status::Ok } else { Status::TooLarge }
}

/// What a job that failed ended with: Cancelled where it was stopped -- what
/// it made taken away, or what it leaves said (`work::is_stop`) -- and
/// Failed with why otherwise.
fn failed(call: &mut Call, why: &str) -> Status {
    if work::is_stop(why) {
        refuse(call, Status::Cancelled, why, None)
    } else {
        refuse(call, Status::Failed, why, None)
    }
}

/// An action's lines, which nobody reads: what it did is its answer.
struct Quiet;

impl Write for Quiet {
    fn write_str(&mut self, _: &str) -> fmt::Result {
        Ok(())
    }
}

/// A job's work: its lines its log on the bus, without the `hv: ` the
/// shell's begin with; its progress the bus's; and a stop asked for by its
/// cancel or by the module's going.
struct Job<'a> {
    call: &'a mut Call,
    unloading: &'a AtomicBool,
    line: String,
}

impl<'a> Job<'a> {
    fn new(call: &'a mut Call, unloading: &'a AtomicBool) -> Job<'a> {
        let mut line = String::new();
        let _ = line.try_reserve_exact(LINE_MAX);
        Job { call, unloading, line }
    }

    /// The line so far, to the log.
    fn flush(&mut self) {
        if !self.line.is_empty() {
            let text = self.line.strip_prefix("hv: ").unwrap_or(&self.line);
            self.call.note(text);
            self.line.clear();
        }
    }

    /// `s` added to the line: what does not fit in its room left out.
    fn push(&mut self, s: &str) {
        let room = LINE_MAX.saturating_sub(self.line.len());
        let mut end = s.len().min(room);
        while !s.is_char_boundary(end) {
            end -= 1;
        }
        self.line.push_str(&s[..end]);
    }
}

impl Write for Job<'_> {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        for piece in s.split_inclusive('\n') {
            match piece.strip_suffix('\n') {
                Some(text) => {
                    self.push(text);
                    self.flush();
                }
                None => self.push(piece),
            }
        }
        Ok(())
    }
}

impl Work for Job<'_> {
    fn progress(&mut self, done: u64, total: u64) {
        self.call.progress(done, total);
    }

    fn cancelled(&self) -> bool {
        self.call.cancelled() || self.unloading.load(Ordering::Acquire)
    }
}

impl Drop for Job<'_> {
    fn drop(&mut self) {
        self.flush();
    }
}

/* ---- the calls ---- */

/// A call's parameters as the bus reads JSON: null for none -- or the call
/// refused.
pub(crate) fn value_of(params: &[u8], call: &mut Call) -> Result<Value, Status> {
    if params.is_empty() {
        return Ok(Value::Null);
    }
    mgmtwire::json::parse(params, &mgmtwire::Limits::PARAMS)
        .map_err(|_| refuse(call, Status::Invalid, "the parameters are not JSON as the bus reads it", None))
}

fn provide(state: &State, method: &str, params: &[u8], call: &mut Call) -> Status {
    let value = match value_of(params, call) {
        Ok(v) => v,
        Err(s) => return s,
    };
    let p = match Params::new(&value) {
        Ok(p) => p,
        Err(e) => return invalid(call, e),
    };
    match method {
        "drain" => drain(state, p, call),
        "migrate_check" => migrate_check(state, p, call),
        "list" => list(state, p, call),
        "get" => get(state, p, call),
        "host" => host(state, p, call),
        "cpu_models" => cpu_models(p, call),
        "networks" => networks(state, p, call),
        "local_images" => local_images(p, call),
        "config_get" => config_get(state, p, call),
        "console_read" => console_read(state, p, call),
        "disks" => disks(state, p, call),
        "disk_io" => disk_io(state, p, call),
        "devices" => devices(state, p, call),
        "pci" => pci(state, p, call),
        "forwards" => forwards(state, p, call),
        "config_set" => config_set(state, p, call),
        "forward_add" => forward_add(state, p, call),
        "forward_del" => forward_del(state, p, call),
        "console_write" => console_write(state, p, call),
        "disk_add" => disk_add(state, p, call),
        "disk_grow" => disk_grow(state, p, call),
        "disk_attach" => disk_attach(state, p, call),
        "disk_detach" => disk_detach(state, p, call),
        "pci_attach" => pci_attach(state, p, call),
        "pci_detach" => pci_detach(state, p, call),
        "snapshot" => snapshot(state, p, call),
        "start" => start(state, p, call),
        "stop" => stop(state, p, call),
        "restart" => restart(state, p, call),
        "capacity" if value.get("name").is_none() => compute(state, p, call),
        "capacity" => create(state, p, call, true),
        "create" if value.get("operation_id").is_some() => crate::receipt::execute(state, p, &value, params, call),
        "create" => create(state, p, call, false),
        "clone" => clone(state, p, call),
        "delete" => delete(state, p, call),
        "image" => image(state, p, call),
        "migrate" => migrate(state, p, call),
        _ => Status::NoMethod,
    }
}

/// `p` done with: refused if it was handed a parameter it does not take.
pub(crate) fn finish(p: Params, call: &mut Call) -> Result<(), Status> {
    p.finish().map_err(|e| invalid(call, e))
}

/// The `name` parameter: a VM's name, as its folder has it.
fn name_param<'a>(p: &mut Params<'a>, key: &'a str, call: &mut Call) -> Result<&'a str, Status> {
    let name = p.str(key, store::NAME_MAX).map_err(|e| invalid(call, e))?;
    if !store::valid_name(name) {
        return Err(refuse(call, Status::Invalid, "is a letter or a digit, then letters, digits, . _ and -, and not \
                                                  digits alone nor all", Some(key)));
    }
    Ok(name)
}

/// The folder of the VM `name`: NotFound where it has none.
fn folder(state: &State, name: &str, call: &mut Call) -> Result<Folder, Status> {
    store::folder_of(&state.vms_root, name).map_err(|e| refuse(call, Status::NotFound, &e, Some("name")))
}

/// The VM on the list `listed` has of the name, if any.
fn on_list<'a>(listed: &'a [Listed], name: &str) -> Option<&'a Listed> {
    listed.iter().find(|l| l.name.as_deref() == Some(name))
}

fn ipv4(w: &mut Writer, key: &str, ip: u32) {
    w.field_str(key, &net::dotted(ip));
}

/// A VM as `list` and `get` say it: its folder's configuration, when it has
/// one, and what of it runs, when it is on the list.
fn vm_json(w: &mut Writer, name: Option<&str>, c: Option<&Result<config::Config, String>>, l: Option<&Listed>,
           doing: Option<&str>, judged: &[(usize, String)]) {
    w.begin_object();
    w.key("name");
    match name.or(l.and_then(|l| l.name.as_deref())) {
        Some(n) => w.str(n),
        None => w.null(),
    }
    w.key("id");
    match l {
        Some(l) => w.uint(u64::from(l.id)),
        None => w.null(),
    }
    let state = match (l, doing) {
        (Some(l), _) => l.state,
        (None, Some(_)) => "busy",
        (None, None) => "off",
    };
    w.field_str("state", state);
    if let Some(doing) = doing {
        w.field_str("being", doing);
    }
    let options = c.and_then(|c| c.as_ref().ok());
    w.field_bool("folder", c.is_some());
    w.field_bool("protected", options.is_some_and(|c| c.protected));
    if let Some(Err(e)) = c {
        w.field_str("error", e);
    }
    let o = options.map(|c| &c.options);
    // No runtime relay exists for a stopped guest. Expose saved rules
    // without making the client fetch every vm.toml to list a host.
    if let Some(o) = o.filter(|o| l.is_none() && !o.forwards.is_empty()) {
        w.key("configured_forwards");
        write_forwards(w, &o.forwards);
    }
    w.key("uuid");
    match l.and_then(|l| l.uuid.as_ref()).or_else(|| o.and_then(|o| o.uuid.as_ref())) {
        Some(u) => w.str(&config::uuid_text(u)),
        None => w.null(),
    }
    let cpus = match (l, o) {
        (Some(l), _) => l.cpus.len() as u64,
        (None, Some(o)) => u64::from(o.cpus.unwrap_or(1)),
        (None, None) => 0,
    };
    w.field_uint("cpus", cpus);
    /* What a start of it gives it: a vm.toml with no `mem` is given the one
     * default whatever its kernel -- `hv create`'s cloud default is written
     * into the file -- and this once said 1024 for one hvboot boots, which a
     * start gave 256. */
    let mem = match (l, o) {
        (Some(l), _) => l.mem_mib,
        (None, Some(o)) => o.mem_mib.unwrap_or(crate::guest::DEFAULT_MEM_MIB),
        (None, None) => 0,
    };
    w.field_uint("memory_mib", mem);
    /* Its NUMA node: where it runs on a machine of nodes, the one its memory
     * was taken from and the share of it found there; otherwise the one its
     * vm.toml asks for, if it does */
    w.key("node");
    match (l.and_then(|l| l.node), o.and_then(|o| o.node)) {
        (Some((node, _)), _) => w.uint(node as u64),
        (None, Some(node)) => w.uint(u64::from(node)),
        (None, None) => w.null(),
    }
    w.key("node_memory_pct");
    match l.and_then(|l| l.node) {
        Some((_, pct)) => w.uint(u64::from(pct)),
        None => w.null(),
    }
    w.field_bool("net", l.is_some_and(|l| l.port.is_some()) || o.is_some_and(|o| o.net));
    let port = l.and_then(|l| l.port).or_else(|| o.and_then(|o| o.port).map(|p| p as usize));
    w.key("port");
    match port {
        Some(p) => w.uint(p as u64),
        None => w.null(),
    }
    w.key("ip");
    match (l.and_then(|l| l.ip), port.filter(|&p| p < net::MAX_PORTS)) {
        (Some(ip), _) => w.str(&net::dotted(ip)),
        /* Not running: the port its vm.toml names has the address it will */
        (None, Some(p)) if l.is_none() => w.str(&net::dotted(net::port_ip(p))),
        _ => w.null(),
    }
    w.key("network");
    match o.and_then(|o| o.network.as_deref()) {
        Some(n) => w.str(n),
        None => w.null(),
    }
    /* The firewall it is judged by: the switch's, where it runs with a NIC;
     * its vm.toml's otherwise -- none in one written before firewalls,
     * which its first start gives one (`Firewalls::adopt`). */
    w.key("firewall");
    let running_on = l.and_then(|l| l.port).and_then(|p| judged.iter().find(|(q, _)| *q == p));
    match running_on.map(|(_, n)| n.as_str()).or_else(|| o.and_then(|o| o.firewall.as_deref())) {
        Some(n) => w.str(n),
        None => w.null(),
    }
    /* Its public address: the switch's, where it runs and has one; its
     * vm.toml's otherwise. */
    w.key("public");
    match l.and_then(|l| l.public).or_else(|| o.and_then(|o| o.public)) {
        Some(a) => w.str(&net::dotted(a)),
        None => w.null(),
    }
    w.key("kernel");
    match (o, l) {
        (Some(o), _) => w.str(&o.kernel),
        (None, Some(l)) => w.str(&l.kernel),
        (None, None) => w.null(),
    }
    if let Some(l) = l {
        w.field_uint("uptime_ms", l.uptime_ms);
        w.field_uint("restarts", u64::from(l.restarts));
        w.field_uint("exits", l.exits);
        w.field_uint("console_bytes", l.console_bytes);
        if !l.reason.is_empty() {
            w.field_str("reason", &l.reason);
        }
    }
    w.end_object();
}

/// The firewall each port of the switch with a VM on it is judged by: what
/// a running VM's row says it is on.
fn judged(state: &State) -> Vec<(usize, String)> {
    state.vms.switch_now().map_or_else(Vec::new, |s| state.vms.firewalls.on_ports(&s))
}

/// The VMs' folders under the root, by name, and what each one's vm.toml
/// says -- or why it cannot be read.
fn folders(state: &State) -> Option<Vec<(String, Result<config::Config, String>)>> {
    let mut all = Vec::new();
    let entries = match kcore::fs::list(&state.vms_root) {
        Ok(entries) => entries,
        Err(kcore::error::Error::NotFound) => return Some(all),
        Err(_) => return None,
    };
    for entry in entries.iter().filter(|e| e.dir) {
        let Ok(name) = core::str::from_utf8(&entry.name) else { continue };
        let Ok(folder) = store::folder_of(&state.vms_root, name) else { continue };
        all.try_reserve(1).ok()?;
        all.push((folder.name.clone(), store::load(&folder)));
    }
    Some(all)
}

fn list(state: &State, p: Params, call: &mut Call) -> Status {
    if let Err(s) = finish(p, call) {
        return s;
    }
    let Some(listed) = state.vms.listed() else {
        return refuse(call, Status::Busy, "no memory for the list of vms", None);
    };
    let Some(folders) = folders(state) else {
        return refuse(call, Status::Busy, "cannot enumerate the VM folders", None);
    };
    let judged = judged(state);
    answer(call, |w| {
        w.begin_object();
        w.key("vms");
        w.begin_list();
        for (name, c) in &folders {
            vm_json(w, Some(name), Some(c), on_list(&listed, name), state.vms.doing(name), &judged);
        }
        /* Being made, with no vm.toml yet; and on the list with no folder,
         * or with one gone meanwhile. */
        for l in &listed {
            if l.name.as_deref().is_none_or(|n| !folders.iter().any(|(f, _)| f == n)) {
                vm_json(w, None, None, Some(l), None, &judged);
            }
        }
        w.end_list();
        w.end_object();
    })
}

fn get(state: &State, mut p: Params, call: &mut Call) -> Status {
    let name = match name_param(&mut p, "name", call) {
        Ok(n) => n,
        Err(s) => return s,
    };
    if let Err(s) = finish(p, call) {
        return s;
    }
    let folder = match folder(state, name, call) {
        Ok(f) => f,
        Err(s) => return s,
    };
    let Some(listed) = state.vms.listed() else {
        return refuse(call, Status::Busy, "no memory for the list of vms", None);
    };
    let loaded = store::load_text(&folder);
    let group = loaded.as_ref().ok().and_then(|(raw, _)| raw.strip_prefix(store::MANAGED))
        .and_then(|s| s.lines().next()).map(String::from);
    let digest = loaded.as_ref().ok().map(|(raw, _)| store::fingerprint(raw));
    let c = loaded.map(|(_, c)| c);
    let options = c.as_ref().ok().map(|c| store::options(&folder, c));
    let doing = state.vms.doing(name);
    let rows = state.forwards.rows();
    let id = on_list(&listed, name).map(|l| l.id);
    let judged = judged(state);
    answer(call, |w| {
        w.begin_object();
        w.key("vm");
        vm_json(w, Some(name), Some(&c), on_list(&listed, name), doing, &judged);
        if let Some(group) = &group { w.field_str("control_group", group); }
        if let Some(digest) = &digest { w.field_str("config_sha256", digest); }
        if let Ok(conf) = &c {
            w.key("config");
            config_json(w, conf);
        }
        if let Some(Ok(o)) = &options {
            w.key("disks");
            disks_json(w, name, &folder, o);
        }
        w.key("forwards");
        w.begin_list();
        for r in rows.iter().filter(|r| Some(r.vm) == id) {
            forward_json(w, r, Some(name));
        }
        w.end_list();
        w.end_object();
    })
}

fn write_forwards(w: &mut Writer, forwards: &[(u16, u16)]) {
    w.begin_list();
    for (host, guest) in forwards {
        w.begin_object();
        w.field_uint("port", u64::from(*host));
        w.field_uint("guest_port", u64::from(*guest));
        w.end_object();
    }
    w.end_list();
}

/// What a vm.toml says, as the host API shows it.
fn config_json(w: &mut Writer, c: &config::Config) {
    let o = &c.options;
    w.begin_object();
    w.field_str("cpu_model", o.processor.model.unwrap_or_default().name());
    if let Some(hz) = o.processor.tsc_hz { w.field_uint("tsc_hz", hz); }
    for (name, value) in [("avx2", o.processor.avx2), ("avx512", o.processor.avx512),
                          ("amx", o.processor.amx), ("aes", o.processor.aes), ("sha", o.processor.sha)] {
        if let Some(value) = value { w.field_bool(name, value); }
    }
    w.field_str("kernel", &o.kernel);
    w.key("initrd");
    match &o.initrd {
        Some(i) => w.str(i),
        None => w.null(),
    }
    w.key("cmdline");
    match &o.cmdline {
        Some(l) => w.str(l),
        None => w.null(),
    }
    w.key("forward");
    write_forwards(w, &o.forwards);
    w.field_bool("restart", o.restart);
    w.field_bool("console_log", c.console_log);
    w.field_bool("has_pci", !o.pci.is_empty());
    w.key("uuid");
    match &o.uuid {
        Some(u) => w.str(&config::uuid_text(u)),
        None => w.null(),
    }
    w.end_object();
}

/// A VM's disks as its vm.toml names them, and how big each file is now.
fn disks_json(w: &mut Writer, name: &str, folder: &Folder, o: &Options) {
    w.begin_list();
    for (path, ro) in &o.disks {
        w.begin_object();
        let file = path.strip_prefix(folder.path.as_str()).and_then(|r| r.strip_prefix('/')).unwrap_or(path);
        w.field_str("file", file);
        w.field_str("path", path);
        /* A device: its size and this boot's name, where it is there. */
        let device = crate::devices::is_device(path).then(|| crate::devices::find(path).ok()).flatten();
        w.key("size_bytes");
        match (&device, kcore::fs::size(path)) {
            (Some(d), _) => w.uint(d.sectors().saturating_mul(d.sector_size())),
            (None, Ok(n)) if crate::devices::is_file(path) => w.uint(n),
            _ => w.null(),
        }
        w.field_bool("device", crate::devices::is_device(path));
        w.key("device_name");
        match &device {
            Some(d) => w.str(d.name().as_str()),
            None => w.null(),
        }
        w.field_bool("read_only", *ro);
        w.field_str("vm", name);
        w.end_object();
    }
    w.end_list();
}

/// What `devices` says of one: its name and id, its size and type, who
/// holds it, which VMs name it, what is on it -- and whether a VM may be
/// given it as it is, and if not why, with every vm.toml read once already
/// (`named`).
fn device_json(w: &mut Writer, named: &crate::devices::Named, vms: &crate::vms::Vms, disk: &kcore::block::Disk) {
    w.begin_object();
    w.field_str("name", disk.name().as_str());
    w.key("id");
    match disk.ident() {
        Some(id) => w.str(id.as_str()),
        None => w.null(),
    }
    w.key("disk");
    match disk.parent() {
        Some((parent, _)) => w.str(parent.name().as_str()),
        None => w.null(),
    }
    w.field_uint("size_bytes", disk.sectors().saturating_mul(disk.sector_size()));
    w.key("type");
    match disk.kind() {
        kcore::block::PartKind::Disk => w.null(),
        kcore::block::PartKind::Gpt(g) => w.str_lossy(&kcore::block::guid_text(&g)),
        kcore::block::PartKind::Mbr(b) => w.str(&alloc::format!("{:#04x}", b)),
    }
    w.key("boots_the_machine");
    match disk.kind().boots_the_machine() {
        Some(what) => w.str(what),
        None => w.null(),
    }
    w.key("held_by");
    match disk.holder() {
        Some(h) => w.str(h.as_str()),
        None => w.null(),
    }
    /* Who holds it or anything overlapping it: what no force gets past. */
    w.key("in_use_by");
    match disk.in_the_way() {
        Some(h) => w.str(h.as_str()),
        None => w.null(),
    }
    /* What is on it, where nothing is in the way of giving it: the disk
     * under nos's root partition is in use, and is not said to hold a
     * partition table as if it could be given. */
    w.key("holds");
    match disk.in_the_way().is_none().then(|| crate::devices::holds(disk)) {
        Some(Ok(Some(what))) => w.str(&alloc::format!("{}", what)),
        _ => w.null(),
    }
    /* Whether a VM may have it as it is: why not, when not. */
    w.key("refused");
    match crate::devices::check_with(named, vms, "", disk, false) {
        Ok(()) => w.null(),
        Err(why) => w.str(&why),
    }
    w.end_object();
}

fn devices(state: &State, p: Params, call: &mut Call) -> Status {
    if let Err(s) = finish(p, call) {
        return s;
    }
    let mut disks = Vec::new();
    for i in 0..kcore::block::Disk::count() {
        if let Some(d) = kcore::block::Disk::at(i) {
            if disks.try_reserve(1).is_err() {
                return refuse(call, Status::Busy, "out of memory", None);
            }
            disks.push(d);
        }
    }
    /* Every vm.toml read once, for all of them. */
    let named = crate::devices::Named::read(&state.vms_root);
    answer(call, |w| {
        w.begin_object();
        w.key("devices");
        w.begin_list();
        for d in &disks {
            device_json(w, &named, &state.vms, d);
        }
        w.end_list();
        w.end_object();
    })
}

/// The longest a device's word is: `dev:` and a name, or an id.
const DEVICE_MAX: usize = kcore::block::IDENT_MAX;

fn disk_attach(state: &State, mut p: Params, call: &mut Call) -> Status {
    let name = match name_param(&mut p, "name", call) {
        Ok(n) => n,
        Err(s) => return s,
    };
    let fields = (|| -> Result<_, Invalid> {
        let device = p.str("device", DEVICE_MAX)?;
        let read_only = p.opt_bool("read_only")?.unwrap_or(false);
        let force = p.opt_bool("force")?.unwrap_or(false);
        Ok((device, read_only, force))
    })();
    let (device, read_only, force) = match fields {
        Ok(f) => f,
        Err(e) => return invalid(call, e),
    };
    if let Err(s) = finish(p, call) {
        return s;
    }
    match crate::devices::attach(&state.vms_root, &state.vms, name, device, read_only, force) {
        Ok(id) => answer(call, |w| {
            w.begin_object();
            w.field_str("vm", name);
            w.field_str("id", &id);
            w.field_bool("read_only", read_only);
            w.end_object();
        }),
        Err(e) => refuse(call, Status::Conflict, &e, Some("device")),
    }
}

fn disk_detach(state: &State, mut p: Params, call: &mut Call) -> Status {
    let name = match name_param(&mut p, "name", call) {
        Ok(n) => n,
        Err(s) => return s,
    };
    let device = match p.str("device", DEVICE_MAX) {
        Ok(d) => d,
        Err(e) => return invalid(call, e),
    };
    if let Err(s) = finish(p, call) {
        return s;
    }
    match crate::devices::detach(&state.vms_root, &state.vms, name, device) {
        Ok(id) => answer(call, |w| {
            w.begin_object();
            w.field_str("vm", name);
            w.field_str("id", &id);
            w.end_object();
        }),
        Err(e) => refuse(call, Status::Conflict, &e, Some("device")),
    }
}

/// The longest a function's address is, bus:dev.fn.
const PCI_ADDRESS_MAX: usize = 16;

/// The host's PCI functions as VMs are given them (`hostpci`, the survey
/// `hv pci` prints).
fn pci(state: &State, p: Params, call: &mut Call) -> Status {
    if let Err(s) = finish(p, call) {
        return s;
    }
    let surveyed = match crate::passthrough::survey() {
        Ok(s) => s,
        Err(e) => return refuse(call, Status::Busy, &e, None),
    };
    let named = crate::hostpci::named(&state.vms_root);
    answer(call, |w| {
        w.begin_object();
        w.key("functions");
        w.begin_list();
        for s in &surveyed {
            w.begin_object();
            w.field_str("address", &crate::hostpci::address(s.bus, s.slot, s.func));
            w.field_str("id", &alloc::format!("{:04x}:{:04x}", s.vendor, s.device));
            w.field_str("class", &alloc::format!("{:02x}.{:02x}", s.class, s.subclass));
            w.field_str("state", if s.driven { "driver" } else if s.kept { "kept" } else { "free" });
            w.field_bool("held", s.held);
            w.field_str("named_by", &crate::hostpci::named_by(&named, s));
            w.field_str("group", &crate::hostpci::group(s));
            w.field_str("reset", s.reset);
            w.field_str("interrupts", &crate::hostpci::interrupts(s));
            w.key("refused");
            match &s.refused {
                Some(why) => w.str(why),
                None => w.null(),
            }
            w.end_object();
        }
        w.end_list();
        w.end_object();
    })
}

/// `name` and `address`, a VM and a function, for `pci_attach` and
/// `pci_detach`.
fn pci_params<'a>(mut p: Params<'a>, call: &mut Call) -> Result<(&'a str, &'a str), Status> {
    let name = name_param(&mut p, "name", call)?;
    let address = p.str("address", PCI_ADDRESS_MAX).map_err(|e| invalid(call, e))?;
    finish(p, call)?;
    Ok((name, address))
}

fn pci_attach(state: &State, p: Params, call: &mut Call) -> Status {
    let (name, address) = match pci_params(p, call) {
        Ok(f) => f,
        Err(s) => return s,
    };
    match crate::hostpci::attach(&state.vms_root, &state.vms, name, address) {
        Ok(at) => answer(call, |w| {
            w.begin_object();
            w.field_str("vm", name);
            w.field_str("address", &at);
            w.end_object();
        }),
        Err(e) => refuse(call, Status::Conflict, &e, Some("address")),
    }
}

fn pci_detach(state: &State, p: Params, call: &mut Call) -> Status {
    let (name, address) = match pci_params(p, call) {
        Ok(f) => f,
        Err(s) => return s,
    };
    match crate::hostpci::detach(&state.vms_root, &state.vms, name, address) {
        Ok(at) => answer(call, |w| {
            w.begin_object();
            w.field_str("vm", name);
            w.field_str("address", &at);
            w.end_object();
        }),
        Err(e) => refuse(call, Status::Conflict, &e, Some("address")),
    }
}

fn forward_json(w: &mut Writer, r: &forward::Row, name: Option<&str>) {
    w.begin_object();
    w.field_uint("port", u64::from(r.port));
    w.key("vm");
    match name {
        Some(n) => w.str(n),
        None => w.null(),
    }
    w.field_uint("id", u64::from(r.vm));
    ipv4(w, "guest_ip", r.guest_ip);
    w.field_uint("guest_port", u64::from(r.guest_port));
    w.field_uint("active", r.active as u64);
    w.field_uint("accepted", r.accepted);
    w.field_uint("refused", r.refused);
    w.field_uint("denied", r.denied);
    w.field_uint("failed", r.failed);
    w.field_uint("stalled", r.stalled);
    w.end_object();
}

fn drain(state: &State, mut p: Params, call: &mut Call) -> Status {
    let ticket = match p.uint("ticket", 1, u64::MAX - 1) {
        Ok(t) => t,
        Err(e) => return invalid(call, e),
    };
    if let Err(s) = finish(p, call) { return s; }
    // A standalone provider call must not permanently seal a host before
    // the registry has committed this exact retirement ticket.
    let me = match nbsdrive::this_host() {
        Ok(name) => name,
        Err(why) => return failed(call, &why),
    };
    let mut body = Vec::new();
    const MAX: usize = 512 * 1024;
    let status = kcore::mgmt::call("cluster", "inventory", b"{}", MAX, &mut |b| {
        if body.try_reserve(b.len()).is_err() { return false; }
        body.extend_from_slice(b);
        true
    });
    let limits = mgmtwire::Limits { bytes: MAX, values: 32768, ..mgmtwire::Limits::PARAMS };
    if status != Status::Ok || !mgmtwire::json::parse(&body, &limits).ok().is_some_and(|v| {
        v.get("confirmed").and_then(Value::as_bool) == Some(true)
            && v.get("hosts").and_then(Value::as_list).unwrap_or_default().iter().any(|h| {
                h.get("name").and_then(Value::as_str) == Some(&me)
                    && h.get("maintenance").and_then(Value::as_bool) == Some(true)
                    && h.get("drain_ticket").and_then(Value::as_u64) == Some(ticket)
            })
    }) {
        return refuse(call, Status::Conflict, "registry drain is not confirmed", Some("ticket"));
    }
    match state.vms.drain(ticket) {
        Ok(()) => answer(call, |w| {
            w.begin_object();
            w.field_uint("drain_ticket", ticket);
            w.end_object();
        }),
        Err(why) => failed(call, &why),
    }
}

fn host(state: &State, p: Params, call: &mut Call) -> Status {
    if let Err(s) = finish(p, call) {
        return s;
    }
    let machine = &state.machine;
    let switch = state.vms.switch_now();
    let listed = state.vms.listed_count();
    let pool = kcore::frame::huge_pool();
    answer(call, |w| {
        w.begin_object();
        let (ticket, pending) = state.vms.admission();
        w.field_uint("drain_ticket", ticket);
        w.field_uint("pending", pending as u64);
        w.field_bool("vnet_active", switch.is_some());
        if let Some((instance, revision, digest)) = state.vms.keeper().and_then(|k| k.observation()) {
            w.field_uint("instance", instance);
            w.field_uint("revision", revision);
            w.field_uint("hosts_digest", digest);
        }
        w.key("extension");
        match machine.ext() {
            Ok(ext) => w.str(ext.vendor().name()),
            Err(_) => w.null(),
        }
        let enabled = machine.hardware_mask();
        // Keep the low word for clients predating the full list.
        w.field_uint("tsc_hz", kcore::time::cycle_counter_hz().unwrap_or(0));
        w.field_bool("tsc_scaling", machine.caps().tsc_scaling());
        w.field_bool("owned_nbs_roots", true);
        w.field_uint("on_cpu_mask", enabled.0[0]);
        w.key("on_cpus");
        w.begin_list();
        for cpu in enabled.iter() {
            w.uint(u64::from(cpu));
        }
        w.end_list();
        w.field_str("vms_root", &state.vms_root);
        w.field_uint("stop_secs", state.stop_secs);
        w.field_str("cores", if state.cores.own() { "own" } else { "shared" });
        w.field_uint("vms_listed", listed as u64);
        w.field_uint("vms_max", crate::vms::MAX_VMS as u64);
        w.field_uint("huge_pool_bytes", pool.blocks * kcore::frame::HUGE_SIZE);
        w.field_uint("huge_pool_free_bytes", pool.free * kcore::frame::HUGE_SIZE);
        w.key("switch");
        match &switch {
            Some(s) => {
                let (to_host, refused, dhcp, foreign) = s.host_counts();
                w.begin_object();
                ipv4(w, "ip", net::HOST_IP);
                w.key("nat");
                match s.nat_address() {
                    Some(ip) => w.str(&net::dotted(ip)),
                    None => w.null(),
                }
                w.field_uint("frames_to_host", to_host);
                w.field_uint("frames_refused", refused);
                w.field_uint("dhcp_answers", dhcp);
                w.field_uint("frames_foreign", foreign);
                w.end_object();
            }
            None => w.null(),
        }
        /* The host's own address on the switch, what its guests reach nos
         * at -- the host API on hv0 among it -- and the address each of its
         * ports gives its VM, by number: a VM with a port of its own
         * (`port`) has it at every start. The same before the switch is
         * made, as it is at the first VM's start. */
        ipv4(w, "host_ip", net::HOST_IP);
        w.key("port_ips");
        w.begin_list();
        for p in 0..net::MAX_PORTS {
            w.str(&net::dotted(net::port_ip(p)));
        }
        w.end_list();
        w.end_object();
    })
}

fn networks(state: &State, p: Params, call: &mut Call) -> Status {
    if let Err(s) = finish(p, call) {
        return s;
    }
    let Some(listed) = state.vms.listed() else {
        return refuse(call, Status::Busy, "no memory for the list of vms", None);
    };
    let switch = state.vms.switch_now();
    let keeper = state.vms.keeper();
    /* Each VM with a port, and the network it is on: None alone -- one of
     * the cluster's by its name there. */
    let mut on: Vec<(String, Option<String>)> = Vec::new();
    for l in &listed {
        let Some(port) = l.port else { continue };
        let name = match &l.name {
            Some(n) => n.clone(),
            None => alloc::format!("vm{}", l.id),
        };
        let network = match keeper.as_ref().and_then(|k| k.said(port)) {
            Some((n, _, _)) => Some(alloc::format!("{}{}", crate::vnet::PREFIX, n)),
            None => switch.as_ref().and_then(|s| s.network_of(port)),
        };
        if on.try_reserve(1).is_ok() {
            on.push((name, network));
        }
    }
    /* The host's networks VMs are on, and every one of the cluster's -- a
     * VM is made on one, as on the host's */
    let cluster = crate::vnet::networks();
    let mut names: Vec<String> = on.iter().filter_map(|(_, n)| n.clone()).collect();
    names.extend(cluster.iter().map(|n| alloc::format!("{}{}", crate::vnet::PREFIX, n.name)));
    names.sort_unstable();
    names.dedup();
    answer(call, |w| {
        w.begin_object();
        w.key("networks");
        w.begin_list();
        for n in &names {
            w.begin_object();
            w.field_str("name", n);
            let of = crate::vnet::cluster_network(n).and_then(|c| cluster.iter().find(|x| x.name == c));
            w.field_bool("cluster", of.is_some());
            if let Some(c) = of {
                w.field_str("subnet", &c.subnet);
                w.field_uint("free", c.free);
            }
            w.key("vms");
            w.begin_list();
            for (vm, _) in on.iter().filter(|(_, net)| net.as_deref() == Some(n.as_str())) {
                w.str(vm);
            }
            w.end_list();
            w.end_object();
        }
        w.end_list();
        w.key("alone");
        w.begin_list();
        for (vm, _) in on.iter().filter(|(_, net)| net.is_none()) {
            w.str(vm);
        }
        w.end_list();
        w.end_object();
    })
}

/// The local image library: regular files directly under `/images`, by name.
/// A missing library is an empty one; a name the API cannot return as text is
/// left out. The image's format is checked from its bytes when it is used.
fn local_images(p: Params, call: &mut Call) -> Status {
    if let Err(s) = finish(p, call) {
        return s;
    }
    let entries = match kcore::fs::list(cloud::LOCAL_DIR) {
        Ok(entries) => entries,
        Err(kcore::error::Error::NotFound) => Vec::new(),
        Err(e) => return refuse(call, Status::Failed, &alloc::format!("{}: {}", cloud::LOCAL_DIR, e), None),
    };
    let mut images = Vec::new();
    for entry in entries.iter().filter(|e| !e.dir) {
        let Ok(name) = core::str::from_utf8(&entry.name) else { continue };
        let Some(path) = store::join(cloud::LOCAL_DIR, name) else {
            return refuse(call, Status::Busy, "out of memory", None);
        };
        if !cloud::is_local(&path) {
            continue;
        }
        if images.try_reserve(1).is_err() {
            return refuse(call, Status::Busy, "out of memory", None);
        }
        images.push((String::from(name), path, entry.size));
    }
    images.sort_unstable_by(|a, b| a.0.cmp(&b.0));
    answer(call, |w| {
        w.begin_object();
        w.key("images");
        w.begin_list();
        for (name, path, size) in &images {
            w.begin_object();
            w.field_str("name", name);
            w.field_str("path", path);
            w.field_uint("size_bytes", *size);
            w.end_object();
        }
        w.end_list();
        w.end_object();
    })
}

fn config_get(state: &State, mut p: Params, call: &mut Call) -> Status {
    let name = match name_param(&mut p, "name", call) {
        Ok(n) => n,
        Err(s) => return s,
    };
    if let Err(s) = finish(p, call) {
        return s;
    }
    let folder = match folder(state, name, call) {
        Ok(f) => f,
        Err(s) => return s,
    };
    let file = store::join(&folder.path, store::CONFIG).unwrap_or_default();
    let prev = store::join(&folder.path, store::CONFIG_PREV).is_some_and(|f| kcore::fs::size(&f).is_ok());
    match kcore::fs::read(&file, config::MAX_BYTES) {
        Ok(bytes) => answer(call, |w| {
            w.begin_object();
            w.field_str_lossy("text", &bytes);
            w.field_bool("prev", prev);
            w.field_str("config_sha256", &store::file_version(&bytes));
            w.end_object();
        }),
        Err(e) => refuse(call, Status::Failed, &alloc::format!("{}: {}", file, e), None),
    }
}

fn console_read(state: &State, mut p: Params, call: &mut Call) -> Status {
    let name = match name_param(&mut p, "name", call) {
        Ok(n) => n,
        Err(s) => return s,
    };
    let from = match p.opt_uint("from", 0, u64::MAX) {
        Ok(f) => f.unwrap_or(0),
        Err(e) => return invalid(call, e),
    };
    let max = match p.opt_uint("max_bytes", 1, CONSOLE_PAGE_MAX) {
        Ok(m) => m.unwrap_or(CONSOLE_PAGE),
        Err(e) => return invalid(call, e),
    };
    let terminal = match p.opt_bool("terminal") {
        Ok(t) => t.unwrap_or(false),
        Err(e) => return invalid(call, e),
    };
    if let Err(s) = finish(p, call) {
        return s;
    }
    match state.vms.console_page(name, from, max as usize, terminal) {
        Ok(page) => answer(call, |w| {
            w.begin_object();
            w.field_uint("from", page.start);
            w.field_uint("next", page.end);
            w.field_uint("total", page.total);
            w.field_str_lossy("text", &page.text);
            w.end_object();
        }),
        Err(e) => refuse(call, Status::NotFound, &e, Some("name")),
    }
}

fn disks(state: &State, mut p: Params, call: &mut Call) -> Status {
    let name = match name_param(&mut p, "name", call) {
        Ok(n) => n,
        Err(s) => return s,
    };
    if let Err(s) = finish(p, call) {
        return s;
    }
    let folder = match folder(state, name, call) {
        Ok(f) => f,
        Err(s) => return s,
    };
    let options = store::load(&folder).and_then(|c| store::options(&folder, &c));
    match options {
        Ok(o) => answer(call, |w| {
            w.begin_object();
            w.key("disks");
            disks_json(w, name, &folder, &o);
            w.end_object();
        }),
        Err(e) => refuse(call, Status::Failed, &e, None),
    }
}

/// `disk_io`: what each disk of a VM on the list has done since its
/// guest's boot -- reads, writes and their bytes, flushes, errors, discards
/// and writes of zeros, and the time its backend took over them, its
/// latency of two looks -- each by the word it was started with, and when
/// that was read: a client makes its rates -- IOPS, bandwidth -- of two.
/// No disks while the guest does not run; how many times it was booted
/// again says where the counters began anew.
fn disk_io(state: &State, mut p: Params, call: &mut Call) -> Status {
    let name = match name_param(&mut p, "name", call) {
        Ok(n) => n,
        Err(s) => return s,
    };
    if let Err(s) = finish(p, call) {
        return s;
    }
    match state.vms.disk_io(name) {
        Ok(io) => answer(call, |w| {
            w.begin_object();
            w.field_str("vm", name);
            w.field_bool("running", io.running);
            w.field_uint("restarts", u64::from(io.restarts));
            w.field_uint("at_ms", io.at_ns / NS_PER_MS);
            w.key("disks");
            w.begin_list();
            for (word, c) in &io.disks {
                w.begin_object();
                w.field_str("file", word);
                w.field_uint("reads", c.reads);
                w.field_uint("writes", c.writes);
                w.field_uint("read_bytes", c.read_bytes);
                w.field_uint("written_bytes", c.written_bytes);
                w.field_uint("flushes", c.flushes);
                w.field_uint("errors", c.errors);
                w.field_uint("discards", c.discards);
                w.field_uint("zeroings", c.zeroings);
                w.field_uint("wait_ns", c.wait_ns);
                w.end_object();
            }
            w.end_list();
            w.end_object();
        }),
        Err(e) if e.starts_with("no vm ") => refuse(call, Status::NotFound, &alloc::format!("{} on the list -- it is \
                                                                                          off", e), Some("name")),
        Err(e) => refuse(call, Status::Busy, &e, None),
    }
}

fn forwards(state: &State, p: Params, call: &mut Call) -> Status {
    if let Err(s) = finish(p, call) {
        return s;
    }
    let rows = state.forwards.rows();
    let names: Vec<Option<String>> = rows.iter().map(|r| state.vms.name_of(r.vm)).collect();
    answer(call, |w| {
        w.begin_object();
        w.key("forwards");
        w.begin_list();
        for (r, n) in rows.iter().zip(names.iter()) {
            forward_json(w, r, n.as_deref());
        }
        w.end_list();
        w.end_object();
    })
}

/* ---- actions ---- */

fn config_set(state: &State, mut p: Params, call: &mut Call) -> Status {
    let name = match name_param(&mut p, "name", call) {
        Ok(n) => n,
        Err(s) => return s,
    };
    let text = match p.text("text", config::MAX_BYTES) {
        Ok(t) => t,
        Err(e) => return invalid(call, e),
    };
    let expected = match p.opt_str("config_sha256", 64) {
        Ok(v) => v,
        Err(e) => return invalid(call, e),
    };
    if let Err(s) = finish(p, call) {
        return s;
    }
    let folder = match folder(state, name, call) {
        Ok(f) => f,
        Err(s) => return s,
    };
    /* Checked as a start would check it: a vm.toml that cannot boot is
     * refused, saying why, and the one there kept. */
    let checked = config::parse(text).and_then(|c| store::options_checked(&folder, &c).map(|_| ()));
    if let Err(e) = checked {
        return refuse(call, Status::Invalid, &e, Some("text"));
    }
    let changed = match store::replace(&state.vms, &folder, text, expected) {
        Ok(Some(c)) => c,
        Ok(None) => return refuse(call, Status::Conflict, "vm.toml changed, reload before saving", Some("config_sha256")),
        Err(e) => return refuse(call, Status::Failed, &e, None),
    };
    answer(call, |w| {
        w.begin_object();
        w.field_bool("changed", changed);
        w.end_object();
    })
}

/// A port parameter: 1 to 65535.
fn port_param<'a>(p: &mut Params<'a>, key: &'a str, call: &mut Call) -> Result<u16, Status> {
    p.uint(key, 1, u64::from(u16::MAX)).map(|n| n as u16).map_err(|e| invalid(call, e))
}

/// Inspect the saved and live CPU and memory settings or edit a stopped
/// guest. The full configuration never has to enter the operation journal.
pub(crate) fn settings(state: &State, data: &[u8], apply: bool, call: &mut Call) -> Status {
    let mut do_it = || -> Result<Status, Status> {
        let value = value_of(data, call)?;
        let mut p = Params::new(&value).map_err(|e| invalid(call, e))?;
        let name = name_param(&mut p, "name", call)?;
        let uuid = p.opt_str("uuid", 36).map_err(|e| invalid(call, e))?
            .map(|s| config::uuid(s).ok_or_else(|| refuse(call, Status::Invalid, "invalid UUID", Some("uuid"))))
            .transpose()?;
        let cpus = p.opt_uint("cpus", 1, hv::MAX_VCPUS as u64).map_err(|e| invalid(call, e))?.map(|n| n as u32);
        let memory = p.opt_uint("memory_mib", 64, hv::run::MAX_MEM_BYTES >> 20).map_err(|e| invalid(call, e))?;
        let expected = if apply {
            if uuid.is_none() || (cpus.is_none() && memory.is_none()) {
                return Err(refuse(call, Status::Invalid, "provide UUID and CPU or memory settings", None));
            }
            Some(p.str("config_sha256", 64).map_err(|e| invalid(call, e))?)
        } else { None };
        finish(p, call)?;
        let folder = folder(state, name, call)?;
        let old = store::settings(&state.vms, &folder, uuid, expected, cpus, memory)
            .map_err(|why| refuse(call, Status::Conflict, &why, None))?;
        if apply {
            return Ok(answer(call, |w| {
                w.begin_object();
                w.field_str("config_sha256", &old.proposed);
                w.field_bool("changed", old.current != old.proposed);
                w.end_object();
            }));
        }
        let listed = state.vms.listed().ok_or_else(|| refuse(call, Status::Busy, "cannot inspect instances", None))?;
        let live = on_list(&listed, name);
        if live.is_some_and(|l| l.uuid != Some(old.uuid)) {
            return Err(refuse(call, Status::Conflict, "running UUID differs", None));
        }
        let phase = live.map_or_else(|| if state.vms.doing(name).is_some() { "busy" } else { "off" }, |l| l.state);
        Ok(answer(call, |w| {
            w.begin_object();
            w.field_str("name", name);
            w.field_str("uuid", &config::uuid_text(&old.uuid));
            w.field_str("config_sha256", &old.current);
            w.field_str("proposed_sha256", &old.proposed);
            w.field_uint("cpus", u64::from(old.cpus));
            w.field_uint("memory_mib", old.memory_mib);
            w.field_str("state", phase);
            if let Some(l) = live {
                w.field_uint("live_cpus", l.cpus.len() as u64);
                w.field_uint("live_memory_mib", l.mem_mib);
            }
            w.end_object();
        }))
    };
    do_it().unwrap_or_else(|s| s)
}

/// One saved and live forward. Refuse replacement of either an existing
/// VM port or a different guest port. The instance hold excludes stop or
/// handover and the edit lock spans the listener bind and config write.
pub(crate) fn guarded_forward(state: &State, data: &[u8], apply: bool, call: &mut Call) -> Status {
    let mut do_it = || -> Result<Status, Status> {
        let value = value_of(data, call)?;
        let mut p = Params::new(&value).map_err(|e| invalid(call, e))?;
        let name = name_param(&mut p, "name", call)?;
        let uuid = config::uuid(p.str("uuid", 36).map_err(|e| invalid(call, e))?)
            .ok_or_else(|| refuse(call, Status::Invalid, "invalid UUID", Some("uuid")))?;
        let port = port_param(&mut p, "port", call)?;
        let change = if apply {
            Some((port_param(&mut p, "guest_port", call)?, p.str("config_sha256", 64).map_err(|e| invalid(call, e))?))
        } else { None };
        finish(p, call)?;
        let folder = folder(state, name, call)?;
        let result = forward_mapping(state, &folder, uuid, port, change)
            .map_err(|why| refuse(call, Status::Conflict, &why, None))?;
        Ok(answer(call, |w| {
            w.begin_object();
            w.field_str("name", name);
            w.field_str("uuid", &config::uuid_text(&uuid));
            w.field_uint("port", u64::from(port));
            w.field_str("config_sha256", &result.digest);
            w.field_bool("running", result.running);
            for (key, value) in [("saved", result.saved), ("listener", result.listener)] {
                w.key(key);
                if let Some(n) = value { w.uint(u64::from(n)); } else { w.null(); }
            }
            w.end_object();
        }))
    };
    do_it().unwrap_or_else(|s| s)
}

struct Mapping {
    digest: String,
    running: bool,
    saved: Option<u16>,
    listener: Option<u16>,
}

fn forward_mapping(state: &State, folder: &Folder, uuid: [u8; 16], port: u16, change: Option<(u16, &str)>)
    -> Result<Mapping, String>
{
    let name = folder.name.as_str();
    let vms = &state.vms;
    let live = vms.status_of(name);
    let mut running = None;
    let _stopped;
    match live {
        Some((id, true)) => {
            if vms.instance(name, uuid) != Some(id) { return Err(String::from("running UUID differs")); }
            if change.is_some() {
                let hold = vms.take_for_state(name, crate::vms::Held::Check)?;
                if hold.folder != folder.path || hold.id != id { return Err(String::from("VM instance changed")); }
                running = Some(hold);
            }
        }
        Some((_, false)) => return Err(String::from("remove the completed instance before editing forwards")),
        None if change.is_some() => _stopped = vms.reserve(name, "configuring a TCP forward")?,
        None => {}
    }
    let edit = state.forwards.edit();
    let listener = match state.forwards.destination(port) {
        Some((id, guest)) if live == Some((id, true)) => Some(guest),
        Some(_) => return Err(String::from("port already forwarded to a different VM")),
        None => None,
    };
    let inspect = || -> Result<Mapping, String> {
        let (raw, config) = store::load_text(folder)?;
        store::unmanaged(&raw)?;
        if config.options.uuid != Some(uuid) || !config.options.net {
            return Err(String::from("VM identity changed or no NIC"));
        }
        let saved = config.options.forwards.iter().find(|f| f.0 == port).map(|f| f.1);
        Ok(Mapping { digest: store::fingerprint(&raw), running: live.is_some(), saved, listener })
    };
    let available = || -> Result<(), String> {
        for (owner, row) in folders(state).ok_or("cannot check other VM definitions")? {
            if owner != name && row.map_err(|_| alloc::format!("cannot verify ports of {}", owner))?
                .options.forwards.iter().any(|f| f.0 == port) {
                return Err(alloc::format!("port {} already saved by {}", port, owner));
            }
        }
        Ok(())
    };
    let old = inspect()?;
    let Some((guest_port, expected)) = change else {
        available()?;
        return Ok(old);
    };
    if old.digest != expected || old.saved.is_some_and(|p| p != guest_port)
        || listener.is_some_and(|p| p != guest_port) {
        return Err(String::from("configuration or TCP destination changed"));
    }
    let persist = || store::checked_update(vms, folder, |raw, c| {
        store::unmanaged(raw)?;
        if c.options.uuid != Some(uuid) || store::fingerprint(raw) != expected {
            return Err(String::from("VM changed under the forward"));
        }
        available()?;
        if old.saved.is_none() {
            c.options.forwards.try_reserve(1).map_err(|_| String::from("out of memory"))?;
            c.options.forwards.push((port, guest_port));
        }
        Ok(())
    }).map(|_| ());
    if let Some(hold) = running.as_ref().filter(|_| listener.is_none()) {
        let slot = hold.port.ok_or("running guest has no NIC")?;
        let switch = vms.switch_now().ok_or("switch unavailable")?;
        let to = forward::To { guest_ip: switch.ip_of(slot), guest_port,
            host: vms.host_nic().ok_or("host interface unavailable")?, outer: vms.outer_nic(), switch, port: slot };
        edit.publish(port, hold.id, to, &|| vms.on_list(hold.id), &mut Quiet, persist)?;
    } else {
        persist()?;
    }
    let mut now = inspect()?;
    now.listener = state.forwards.destination(port).filter(|(id, _)| live == Some((*id, true))).map(|(_, p)| p);
    Ok(now)
}

fn forward_add(state: &State, mut p: Params, call: &mut Call) -> Status {
    let name = match name_param(&mut p, "name", call) {
        Ok(n) => n,
        Err(s) => return s,
    };
    let (port, guest_port) = match (port_param(&mut p, "port", call), port_param(&mut p, "guest_port", call)) {
        (Ok(a), Ok(b)) => (a, b),
        (Err(s), _) | (_, Err(s)) => return s,
    };
    if let Err(s) = finish(p, call) {
        return s;
    }
    let folder = match folder(state, name, call) {
        Ok(f) => f,
        Err(s) => return s,
    };
    let edit = state.forwards.edit();
    /* nos's port relayed to another VM now is that VM's. */
    let id = state.vms.status_of(name).map(|(id, _)| id);
    if let Some(other) = state.forwards.vm_of(port).filter(|&vm| Some(vm) != id) {
        return refuse(call, Status::Conflict, &alloc::format!("port {} is forwarded to vm {}", port, other), Some("port"));
    }
    let kept = store::update(&state.vms, &folder, |c| {
        c.options.forwards.retain(|&(host, _)| host != port);
        c.options.forwards.try_reserve(1).map_err(|_| String::from("out of memory"))?;
        c.options.forwards.push((port, guest_port));
        Ok(())
    });
    let kept = match kept {
        Ok(k) => k,
        Err(e) => return refuse(call, Status::Invalid, &e, None),
    };
    /* Running: relayed from now on too -- a forward to it on that port
     * taken away first, for its guest port may be another. */
    let mut live = false;
    if let (Some(id), Some(host), Some(switch)) = (id, state.vms.host_nic(), state.vms.switch_now()) {
        if let Some(vm_port) = state.vms.port_of(id) {
            if state.forwards.vm_of(port) == Some(id) {
                let _ = edit.remove(port);
            }
            let to = forward::To {
                guest_ip: switch.ip_of(vm_port), guest_port, host, outer: state.vms.outer_nic(), switch, port: vm_port,
            };
            match edit.publish(port, id, to, &|| state.vms.on_list(id), &mut Quiet, || Ok(())) {
                Ok(()) => live = true,
                Err(e) => return refuse(call, Status::Failed, &alloc::format!("kept in its vm.toml, but not relayed now \
                                                                               -- {}", e), None),
            }
        }
    }
    answer(call, |w| {
        w.begin_object();
        w.field_bool("kept", kept);
        w.field_bool("live", live);
        w.end_object();
    })
}

fn forward_del(state: &State, mut p: Params, call: &mut Call) -> Status {
    let name = match name_param(&mut p, "name", call) {
        Ok(n) => n,
        Err(s) => return s,
    };
    let port = match port_param(&mut p, "port", call) {
        Ok(port) => port,
        Err(s) => return s,
    };
    if let Err(s) = finish(p, call) {
        return s;
    }
    let folder = match folder(state, name, call) {
        Ok(f) => f,
        Err(s) => return s,
    };
    let edit = state.forwards.edit();
    let kept = match store::update(&state.vms, &folder, |c| {
        c.options.forwards.retain(|&(host, _)| host != port);
        Ok(())
    }) {
        Ok(k) => k,
        Err(e) => return refuse(call, Status::Failed, &e, None),
    };
    let id = state.vms.status_of(name).map(|(id, _)| id);
    let live = id.is_some() && state.forwards.vm_of(port) == id && edit.remove(port).is_ok();
    if !kept && !live {
        return refuse(call, Status::NotFound, &alloc::format!("port {} is not forwarded to {}", port, name),
                      Some("port"));
    }
    answer(call, |w| {
        w.begin_object();
        w.field_bool("kept", kept);
        w.field_bool("live", live);
        w.end_object();
    })
}

fn console_write(state: &State, mut p: Params, call: &mut Call) -> Status {
    let name = match name_param(&mut p, "name", call) {
        Ok(n) => n,
        Err(s) => return s,
    };
    /* Keys as a terminal sends them: control keys and escape sequences
     * too, which the guest's line editor reads. */
    let text = match p.any("text", TYPE_MAX) {
        Ok(t) => t,
        Err(e) => return invalid(call, e),
    };
    if let Err(s) = finish(p, call) {
        return s;
    }
    match state.vms.type_at(name, text.as_bytes()) {
        Ok(n) => answer(call, |w| {
            w.begin_object();
            w.field_uint("queued", n as u64);
            w.end_object();
        }),
        Err(e) => refuse(call, Status::Conflict, &e, None),
    }
}

/// A disk's file in a VM's folder: a name of letters, digits, `.`, `_` and
/// `-`, none of the folder's own files' (`store::folders_own`).
fn file_param<'a>(p: &mut Params<'a>, call: &mut Call) -> Result<&'a str, Status> {
    let file = p.str("file", FILE_MAX).map_err(|e| invalid(call, e))?;
    let ok = !file.starts_with('.') && file.bytes().all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'_' | b'-'))
        && !store::folders_own(file);
    if !ok {
        return Err(refuse(call, Status::Invalid, "is a file's name in the folder: letters, digits, . _ and -",
                          Some("file")));
    }
    Ok(file)
}

fn disk_add(state: &State, mut p: Params, call: &mut Call) -> Status {
    let name = match name_param(&mut p, "name", call) {
        Ok(n) => n,
        Err(s) => return s,
    };
    let file = match file_param(&mut p, call) {
        Ok(f) => f,
        Err(s) => return s,
    };
    let size = match p.uint("size_bytes", MIB, u64::MAX) {
        Ok(s) => s,
        Err(e) => return invalid(call, e),
    };
    if let Err(s) = finish(p, call) {
        return s;
    }
    let folder = match folder(state, name, call) {
        Ok(f) => f,
        Err(s) => return s,
    };
    let Some(path) = store::join(&folder.path, file) else {
        return refuse(call, Status::Busy, "out of memory", None);
    };
    /* Made new, its size a hole, before its vm.toml names it -- and taken
     * away again if its vm.toml will not. */
    match kcore::fs::create(&path, &[]) {
        Ok(()) => {}
        Err(kcore::error::Error::Busy) => {
            return refuse(call, Status::Conflict, &alloc::format!("{} is there already", path), Some("file"));
        }
        Err(e) => return refuse(call, Status::Failed, &alloc::format!("{} could not be made -- {}", path, e), None),
    }
    let grown = kcore::fs::File::open(&path, true).and_then(|f| f.set_len(size));
    let named = grown.map_err(|e| alloc::format!("{}: {} bytes do not fit there -- {}", path, size, e))
        .and_then(|()| store::update(&state.vms, &folder, |c| {
            c.options.disks.try_reserve(1).map_err(|_| String::from("out of memory"))?;
            c.options.disks.push((String::from(file), false));
            Ok(())
        }));
    if let Err(e) = named {
        let _ = kcore::fs::remove(&path);
        return refuse(call, Status::Failed, &e, None);
    }
    answer(call, |w| {
        w.begin_object();
        w.field_str("path", &path);
        w.field_uint("size_bytes", size);
        w.end_object();
    })
}

fn disk_grow(state: &State, mut p: Params, call: &mut Call) -> Status {
    let name = match name_param(&mut p, "name", call) {
        Ok(n) => n,
        Err(s) => return s,
    };
    let file = match file_param(&mut p, call) {
        Ok(f) => f,
        Err(s) => return s,
    };
    let size = match p.uint("size_bytes", 1, u64::MAX) {
        Ok(s) => s,
        Err(e) => return invalid(call, e),
    };
    if let Err(s) = finish(p, call) {
        return s;
    }
    let folder = match folder(state, name, call) {
        Ok(f) => f,
        Err(s) => return s,
    };
    if let Some((id, _)) = state.vms.status_of(name) {
        return refuse(call, Status::Conflict, &alloc::format!("vm {} is {} -- its disks are held: stop it first", id,
                                                              name), Some("name"));
    }
    let o = match store::load(&folder).and_then(|c| store::options(&folder, &c)) {
        Ok(o) => o,
        Err(e) => return refuse(call, Status::Failed, &e, None),
    };
    let Some(path) = store::join(&folder.path, file) else {
        return refuse(call, Status::Busy, "out of memory", None);
    };
    match o.disks.iter().find(|(d, _)| *d == path) {
        Some((_, true)) => return refuse(call, Status::Conflict, "is a disk it reads only", Some("file")),
        Some((_, false)) => {}
        None => return refuse(call, Status::NotFound, "is none of its disks", Some("file")),
    }
    match cloud::grow(&path, Some(size)) {
        Ok(n) => answer(call, |w| {
            w.begin_object();
            w.field_uint("size_bytes", n);
            w.end_object();
        }),
        Err(e) => refuse(call, Status::Failed, &e, Some("size_bytes")),
    }
}

/* ---- jobs ---- */

/// Refused when the folder of `name` says it is protected -- or its vm.toml
/// cannot be read, which may say so, as `store::delete` takes it -- and the
/// call does not say `force`: the folder the VM on the list by that name was
/// started from -- which may be anywhere -- or, with none on the list, the
/// one under the VMs' folder. A VM with no folder is no folder's to protect.
fn guarded(state: &State, name: &str, force: bool, call: &mut Call) -> Result<(), Status> {
    if let Some(f) = state.vms.folder_listed(name) {
        if store::load_text(&f).is_ok_and(|(raw, _)| raw.starts_with(store::MANAGED)) {
            return Err(refuse(call, Status::Conflict, "change managed power through control", Some("name")));
        }
    }
    if force {
        return Ok(());
    }
    let folder = state.vms.folder_listed(name).or_else(|| store::folder_of(&state.vms_root, name).ok());
    let why = match folder.map(|f| store::load(&f)) {
        Some(Ok(c)) if c.protected => alloc::format!("{} is protected -- force does it all the same", name),
        Some(Err(e)) => alloc::format!("{} -- whether {} is protected is not known: force does it all the same", e,
                                       name),
        _ => return Ok(()),
    };
    Err(refuse(call, Status::Conflict, &why, Some("force")))
}

/// Check once when the job runs and again under the folder hold.
fn identity(state: &State, name: &str, p: &mut Params, call: &mut Call) -> Result<Option<[u8; 16]>, Status> {
    let want = match p.opt_str("expected_uuid", 36) {
        Ok(None) => return Ok(None),
        Ok(Some(want)) => config::uuid(want),
        Err(e) => return Err(invalid(call, e)),
    };
    let f = folder(state, name, call)?;
    let c = store::load(&f).map_err(|why| failed(call, &why))?;
    if want.is_some() && c.options.uuid == want {
        Ok(want)
    } else {
        Err(refuse(call, Status::Conflict, "VM identity changed", Some("expected_uuid")))
    }
}

/// A guarded operation on a running VM follows its instance even if the
/// name is reused while the operator's command is in flight.
fn instance(state: &State, name: &str, p: &mut Params, call: &mut Call) -> Result<String, Status> {
    let Some(uuid) = identity(state, name, p, call)? else { return Ok(String::from(name)) };
    state.vms.instance(name, uuid).map(|id| alloc::format!("{}", id))
        .ok_or_else(|| refuse(call, Status::Conflict, "running VM identity changed", Some("expected_uuid")))
}

fn start(state: &State, mut p: Params, call: &mut Call) -> Status {
    let name = match name_param(&mut p, "name", call) {
        Ok(n) => n,
        Err(s) => return s,
    };
    let expected = match identity(state, name, &mut p, call) {
        Ok(v) => v,
        Err(s) => return s,
    };
    if let Err(s) = finish(p, call) {
        return s;
    }
    if let Err(e) = hv::run::ensure_runnable(&state.machine) {
        return refuse(call, Status::Unsupported, &alloc::format!("no guest can run here -- {}", e), None);
    }
    let folder = match folder(state, name, call) {
        Ok(f) => f,
        Err(s) => return s,
    };
    if let Some((id, _)) = state.vms.status_of(name) {
        return refuse(call, Status::Conflict, &alloc::format!("vm {} is {} already", id, name), Some("name"));
    }
    let started = {
        let mut job = Job::new(call, &state.unloading);
        state.vms.start_from(&state.machine, &state.cores, &state.forwards, folder, expected, &mut job)
    };
    match started {
        Ok(id) => answer(call, |w| {
            w.begin_object();
            w.field_uint("id", u64::from(id));
            w.end_object();
        }),
        Err(e) => failed(call, &e),
    }
}

fn stop(state: &State, mut p: Params, call: &mut Call) -> Status {
    let name = match name_param(&mut p, "name", call) {
        Ok(n) => n,
        Err(s) => return s,
    };
    let secs = match p.opt_uint("secs", 0, crate::vms::WAIT_MAX_S) {
        Ok(s) => s.unwrap_or(crate::vms::STOP_DEFAULT_S),
        Err(e) => return invalid(call, e),
    };
    let force = match p.opt_bool("force") {
        Ok(f) => f.unwrap_or(false),
        Err(e) => return invalid(call, e),
    };
    let word = match instance(state, name, &mut p, call) {
        Ok(v) => v,
        Err(s) => return s,
    };
    if let Err(s) = finish(p, call) {
        return s;
    }
    if let Err(s) = guarded(state, name, force, call) {
        return s;
    }
    if state.vms.id_of(name).is_err() {
        return refuse(call, Status::NotFound, &alloc::format!("{} is not on the list -- not started", name),
                      Some("name"));
    }
    /* The module's going stops it where it is; the job's cancel -- a
     * person's -- stops the waiting and leaves it as it is, its power
     * button pressed: the guest was once stopped at once, perhaps in the
     * middle of the shutdown the same job had asked it for. */
    let stopped = {
        let job = Job::new(call, &state.unloading);
        state.vms.stop_vm(&word, secs, &state.forwards, &|| job.unloading.load(Ordering::Acquire),
                          &|| job.call.cancelled())
    };
    match stopped {
        Ok(s) => answer(call, |w| {
            w.begin_object();
            w.field_uint("id", u64::from(s.id));
            w.field_str("reason", &s.reason);
            w.field_str("asked", s.asked.name());
            w.field_uint("forwards_taken", s.forwarded as u64);
            w.end_object();
        }),
        Err(e) => failed(call, &e),
    }
}

fn restart(state: &State, mut p: Params, call: &mut Call) -> Status {
    let name = match name_param(&mut p, "name", call) {
        Ok(n) => n,
        Err(s) => return s,
    };
    let force = match p.opt_bool("force") {
        Ok(f) => f.unwrap_or(false),
        Err(e) => return invalid(call, e),
    };
    let word = match instance(state, name, &mut p, call) {
        Ok(v) => v,
        Err(s) => return s,
    };
    if let Err(s) = finish(p, call) {
        return s;
    }
    /* A reset with no power button pressed first: as much a stop of what
     * runs in it as a stop, and as protected. */
    if let Err(s) = guarded(state, name, force, call) {
        return s;
    }
    if state.vms.id_of(name).is_err() {
        return refuse(call, Status::NotFound, &alloc::format!("{} is not on the list -- start it", name),
                      Some("name"));
    }
    let restarted = {
        let job = Job::new(call, &state.unloading);
        state.vms.restart_vm(&word, &|| job.cancelled())
    };
    match restarted {
        Ok(id) => answer(call, |w| {
            w.begin_object();
            w.field_uint("id", u64::from(id));
            w.end_object();
        }),
        Err(e) => failed(call, &e),
    }
}

/// Check the defaults without allocating a VM or requiring free guest memory.
fn cpu_models(p: Params, call: &mut Call) -> Status {
    if let Err(s) = finish(p, call) { return s; }
    answer(call, |w| {
        w.begin_object();
        w.key("models");
        w.begin_list();
        for model in hv::model::Model::ALL {
            let check = crate::guest::check_model(model);
            w.begin_object();
            w.field_str("name", model.name());
            w.field_bool("available", check.is_ok());
            if let Err(why) = check { w.field_str("reason", &why); }
            w.end_object();
        }
        w.end_list();
        w.end_object();
    })
}

fn dimensions(p: &mut Params, call: &mut Call) -> Result<(bool, Options), Status> {
    let windows = match p.opt_str("os", 7) {
        Ok(None | Some("linux")) => false,
        Ok(Some("windows")) => true,
        Ok(Some(_)) => return Err(refuse(call, Status::Invalid, "is \"linux\" or \"windows\"", Some("os"))),
        Err(e) => return Err(invalid(call, e)),
    };
    let fields = (|| -> Result<_, Invalid> {
        let mem_mib = p.opt_uint("memory_mib", 64, u64::MAX)?;
        let cpus = p.opt_uint("cpus", 1, u64::from(u32::MAX))?.map(|n| n as u32);
        let node = p.opt_uint("node", 0, u64::from(u32::MAX))?.map(|n| n as u32);
        let model = p.opt_str("cpu_model", 32)?.map(|s| hv::model::Model::parse(s)
            .ok_or(Invalid { field: "cpu_model", why: "unknown CPU model" })).transpose()?;
        let processor = hv::model::Request {
            tsc_hz: p.opt_uint("tsc_hz", hv::run::MIN_HZ, hv::run::MAX_HZ)?,
            model, avx2: p.opt_bool("avx2")?, avx512: p.opt_bool("avx512")?,
            amx: p.opt_bool("amx")?, aes: p.opt_bool("aes")?, sha: p.opt_bool("sha")?,
        };
        processor.resolve().map_err(|why| Invalid { field: "cpu_model", why })?;
        Ok(Options { mem_mib, cpus, node, processor, ..Options::default() })
    })();
    Ok((windows, fields.map_err(|e| invalid(call, e))?))
}

fn budget<'a>(p: &mut Params<'a>) -> Result<capacity::Budget, Invalid<'a>> {
    let group = p.opt_str("budget_group", 32)?;
    let Some(id) = group else { return Ok(capacity::Budget::default()) };
    let group = codec::unhex(id).ok_or(Invalid { field: "budget_group", why: "invalid group" })?;
    let cpus = p.opt_uint("reserved_cpus", 0, u64::MAX)?;
    let mib = p.opt_uint("reserved_mib", 0, u64::MAX)?;
    Ok(capacity::Budget { group: Some(group), cpus: cpus.unwrap_or(0), mib: mib.unwrap_or(0) })
}

fn compute(state: &State, mut p: Params, call: &mut Call) -> Status {
    let budget = match budget(&mut p) { Ok(v) => v, Err(e) => return invalid(call, e) };
    let (windows, o) = match dimensions(&mut p, call) {
        Ok(v) => v,
        Err(s) => return s,
    };
    if let Err(s) = finish(p, call) {
        return s;
    }
    if capacity::Admission::busy() {
        return refuse(call, Status::Busy, "automatic creation in progress", None);
    }
    match capacity::compute(state, o, windows, budget) {
        Ok(info) => answer(call, |w| {
            w.begin_object();
            info.write(w);
            w.end_object();
        }),
        Err(why) => refuse(call, Status::Conflict, &why, None),
    }
}

pub(crate) fn create(state: &State, mut p: Params, call: &mut Call, inspect: bool) -> Status {
    let budget = match budget(&mut p) { Ok(v) => v, Err(e) => return invalid(call, e) };
    let name = match name_param(&mut p, "name", call) {
        Ok(n) => n,
        Err(s) => return s,
    };
    /* What its disk is made of: a cloud's image by its URL, a file directly
     * under `/images`, or an image of NBS's by its name -- one of the three. */
    let given = (|| -> Result<_, Invalid> {
        Ok((p.opt_str("url", URL_MAX)?, p.opt_str("file", store::PATH_MAX)?, p.opt_str("image", IMAGE_MAX)?))
    })();
    let (url, file, image) = match given {
        Ok(given) => given,
        Err(e) => return invalid(call, e),
    };
    let source = match (url, file, image) {
        (Some(u), None, None) if cloud::is_url(u) => cloud::Source::Url(u),
        (Some(_), None, None) => {
            return refuse(call, Status::Invalid, "is an http:// or https:// URL", Some("url"));
        }
        (None, Some(f), None) if cloud::is_local(f) => cloud::Source::File(f),
        (None, Some(_), None) => {
            return refuse(call, Status::Invalid, "is a file's path directly under /images", Some("file"));
        }
        (None, None, Some(i)) => match i.strip_prefix("nbs:").unwrap_or(i) {
            "" => return refuse(call, Status::Invalid, "is an image's name", Some("image")),
            i => cloud::Source::Image(i),
        },
        // The URL and its credentials are sent only to the chosen host.
        (None, None, None) if inspect => cloud::Source::Url(""),
        (None, None, None) => {
            return refuse(call, Status::Invalid,
                          "is wanted -- or a local image, `file`, or an image of NBS's, `image`", Some("url"));
        }
        (Some(_), None, Some(_)) => {
            return refuse(call, Status::Invalid, "is given with a URL: a VM is made of one image", Some("image"));
        }
        _ => {
            return refuse(call, Status::Invalid,
                          "is given with another source: a VM is made of one URL, local file or NBS image",
                          Some("file"));
        }
    };
    let (windows, mut o) = match dimensions(&mut p, call) {
        Ok(v) => v,
        Err(s) => return s,
    };
    let automatic = match p.opt_bool("check_capacity") {
        Ok(v) => v.unwrap_or(false),
        Err(e) => return invalid(call, e),
    };
    let fields = (|| -> Result<_, Invalid> {
        let size = p.opt_uint("size_bytes", 1, u64::MAX)?;
        let network = p.opt_str("network", config::NETWORK_NAME_MAX)?;
        let firewall = p.opt_str("firewall", firewall::NAME_MAX)?;
        let public = p.opt_str("public", PUBLIC_MAX)?;
        let password = p.opt_str("password", cloud::MAX_PASSWORD)?;
        let user_data = p.opt_text("user_data", cloud::MAX_USER_DATA)?;
        let port = p.opt_uint("port", 0, net::MAX_PORTS as u64 - 1)?;
        let protected = p.opt_bool("protected")?.unwrap_or(false);
        let start = p.opt_bool("start")?.unwrap_or(false);
        let onto = p.opt_str("onto", DEVICE_MAX)?;
        let force = p.opt_bool("force")?.unwrap_or(false);
        Ok((size, network, firewall, public, password, user_data, port, protected, start, onto,
            force))
    })();
    let (size, network, firewall, public, password, user_data, port, protected, start, onto, force) =
        match fields {
        Ok(f) => f,
        Err(e) => return invalid(call, e),
    };
    let forwards = match forwards_param(&mut p, call) {
        Ok(f) => f,
        Err(s) => return s,
    };
    if let Err(s) = finish(p, call) {
        return s;
    }
    let nodes = kcore::numa::node_count() as u64;
    if o.node.is_some_and(|n| u64::from(n) >= nodes) {
        return refuse(call, Status::Invalid, &alloc::format!("is a NUMA node of this machine's: it has {} (system.numa)",
                                                             nodes), Some("node"));
    }
    if network.is_some_and(|n| !config::valid_network(n)) {
        return refuse(call, Status::Invalid, "is a network's name -- a letter or a digit, then letters, digits, . _ \
                                              and -; vnet: before it for one of the cluster's",
                      Some("network"));
    }
    let public = match public.map(config::public) {
        Some(None) => return refuse(call, Status::Invalid, "is an address a host may have -- a.b.c.d", Some("public")),
        Some(Some(a)) => Some(a),
        None => None,
    };
    /* A firewall there is no file of would keep it from starting: said
     * before an image is fetched for it. On a network of the cluster's it
     * is the cluster's, which vnet says of as the port is made. */
    let cluster = network.is_some_and(|n| config::cluster_network(n).is_some());
    if let Some(f) = firewall.filter(|_| !cluster) {
        if let Err(e) = state.vms.firewalls.rows(Some(f)) {
            let status = if matches!(e, Refused::Failed(_)) { Status::Failed } else { Status::Invalid };
            return refuse(call, status, e.text(), Some("firewall"));
        }
    }
    /* The user-data is what cloud-init reads: a password beside it was
     * dropped without a word, the answer saying `keys: 0`. */
    if password.is_some() && user_data.is_some() {
        return refuse(call, Status::Invalid, "is given in the user-data, when the call gives user-data of its own",
                      Some("password"));
    }
    if windows && (password.is_some() || user_data.is_some()) {
        return refuse(call, Status::Invalid,
                      "is cloud-init's: a Windows image must already contain its users and remote access",
                      if password.is_some() { Some("password") } else { Some("user_data") });
    }
    if store::folder_of(&state.vms_root, name).is_ok() {
        return refuse(call, Status::Conflict, &alloc::format!("{} is there already", name), Some("name"));
    }
    /* What would keep it from starting is said before an image is fetched
     * for it: a relay of nos's port another VM has now. */
    if let Some(&(host, _)) = forwards.iter().find(|(host, _)| state.forwards.vm_of(*host).is_some()) {
        return refuse(call, Status::Conflict, &alloc::format!("nos's port {} is forwarded to another vm now", host),
                      Some("forwards"));
    }
    if start {
        if let Err(e) = hv::run::ensure_runnable(&state.machine) {
            return refuse(call, Status::Unsupported, &alloc::format!("no guest can run here -- {}", e), Some("start"));
        }
    }
    o.network = network.map(String::from);
    o.firewall = firewall.map(String::from);
    o.public = public;
    o.port = port.map(|n| n as u32);
    o.forwards = forwards;
    let recipe = cloud::Recipe { source, windows, size, onto, force, password, hvboot: cloud::HVBOOT, user_data,
                                 protected };
    // The guard covers the final check, image creation and optional
    // start, including all early exits. Probes take no reservation.
    // Explicit destinations may use a raw device outside the allocator's
    // disk policy. A bound start must still respect its compute budget.
    let check_compute = automatic || (start && budget.group.is_some());
    let _admission = if check_compute && !inspect {
        let Some(guard) = capacity::Admission::begin() else {
            return refuse(call, Status::Busy, "automatic creation in progress", None);
        };
        Some(guard)
    } else {
        None
    };
    if check_compute && !automatic && !inspect {
        if let Err(why) = capacity::compute(state, o.clone(), windows, budget) {
            return refuse(call, Status::Conflict, &why, None);
        }
    }
    if automatic || inspect {
        if inspect && capacity::Admission::busy() {
            return refuse(call, Status::Busy, "automatic creation in progress", None);
        }
        let info = match capacity::compute(state, o.clone(), windows, budget) {
            Ok(info) => info,
            Err(why) => return refuse(call, Status::Conflict, &why, None),
        };
        let disk = match capacity::inspect(state, name, &recipe, &o) {
            Ok(disk) => disk,
            Err(why) => return refuse(call, Status::Conflict, &why, None),
        };
        if inspect {
            return answer(call, |w| {
                w.begin_object();
                info.write(w);
                disk.write(w);
                w.end_object();
            });
        }
    }
    // Keep the new identity across the gap between creating and starting.
    let uuid = crate::guest::random_uuid();
    o.uuid = Some(uuid);
    let mut job = Job::new(call, &state.unloading);
    let recheck = (check_compute && start).then(|| o.clone());
    let created = cloud::create(&state.vms_root, &state.vms, name, &recipe, o, &mut job);
    /* Started once it is made, when asked: by the same job, its reservation
     * of the name given back by now. */
    let started = match &created {
        Ok(_) if start && !job.cancelled() => Some(store::folder_of(&state.vms_root, name).and_then(|folder| {
            if let Some(options) = recheck { capacity::compute(state, options, windows, budget)?; }
            state.vms.start_from(&state.machine, &state.cores, &state.forwards, folder, Some(uuid), &mut job)
        })),
        _ => None,
    };
    drop(job);
    match (created, started) {
        (Ok(_), Some(Err(e))) => failed(call, &alloc::format!("{} was made, but did not start -- {}", name, e)),
        (Ok(c), started) => answer(call, |w| {
            w.begin_object();
            w.field_str("name", name);
            w.field_str("uuid", &config::uuid_text(&uuid));
            w.field_str("file", &c.file);
            w.field_uint("disk_bytes", c.disk_bytes);
            w.field_uint("keys", c.keys as u64);
            w.key("port");
            match port {
                Some(p) => w.uint(p),
                None => w.null(),
            }
            w.key("id");
            match started {
                Some(Ok(id)) => w.uint(u64::from(id)),
                _ => w.null(),
            }
            w.end_object();
        }),
        (Err(e), _) => failed(call, &e),
    }
}

/// What a volume's name may be, said where one is refused.
const VOLUME_NAME: &str = "is a volume's name: lowercase letters, digits, . _ and -, a letter or a digit first, up to 63";

/// `snapshot`: a snapshot named `snapshot` of a disk of VM `name`'s that is
/// a volume of NBS's -- its first disk, or `disk`, one of its `nbs:` disks
/// -- taken as `nbs volume snapshot` takes one: where the VM runs here, its
/// guest's session paused for it, the disk as a power cut would leave it;
/// of one that runs on another host, refused, naming that host. A VM of a
/// file or a device has no snapshot: a clone copies it whole.
fn snapshot(state: &State, mut p: Params, call: &mut Call) -> Status {
    let name = match name_param(&mut p, "name", call) {
        Ok(n) => n,
        Err(s) => return s,
    };
    let (snap, disk) = match (p.str("snapshot", IMAGE_MAX), p.opt_str("disk", DEVICE_MAX)) {
        (Ok(s), Ok(d)) => (s, d),
        (Err(e), _) | (_, Err(e)) => return invalid(call, e),
    };
    if let Err(s) = finish(p, call) {
        return s;
    }
    if !nbsmeta::valid_volume(snap) {
        return refuse(call, Status::Invalid, VOLUME_NAME, Some("snapshot"));
    }
    let folder = match folder(state, name, call) {
        Ok(f) => f,
        Err(s) => return s,
    };
    let options = match store::load(&folder).and_then(|c| store::options(&folder, &c)) {
        Ok(o) => o,
        Err(e) => return refuse(call, Status::Failed, &e, None),
    };
    let (word, field) = match disk {
        Some(d) => match options.disks.iter().find(|(w, _)| w.as_str() == d) {
            Some((w, _)) => (w.as_str(), "disk"),
            None => return refuse(call, Status::NotFound, &alloc::format!("is none of {}'s disks", name), Some("disk")),
        },
        None => match options.disks.first() {
            Some((w, _)) => (w.as_str(), "name"),
            None => return refuse(call, Status::NotFound, &alloc::format!("{} has no disk", name), Some("name")),
        },
    };
    let crate::devices::Source::Volume(volume) = crate::devices::source(word) else {
        return refuse(call, Status::Conflict, &alloc::format!("{}'s disk {} is no volume of NBS's, and a snapshot is of \
                                                              one -- a clone of the vm copies it whole", name, word),
                      Some(field));
    };
    match crate::nbs::snapshot(volume, snap) {
        Ok(id) => answer(call, |w| {
            w.begin_object();
            w.field_str("vm", name);
            w.field_str("volume", volume);
            w.field_str("snapshot", snap);
            w.field_uint("number", u64::from(id));
            w.end_object();
        }),
        Err(e) => failed(call, &e),
    }
}

/// `migrate`: running VM `name` moved to host `host` of the cluster's, as
/// `hv migrate` moves it (plans/vm-migration.md) -- live, or `cold`: paused
/// for the whole copy. Its log the command's lines, its progress the memory
/// sent; a cancel, or the module's going, before its last round's end leaves
/// it running here as it was, and after it is not heard: the VM is the
/// other host's from there. Refused where it cannot go -- its disk not a
/// volume, the other host's CPU or its folder there -- running on.
fn migrate_check(state: &State, mut p: Params, call: &mut Call) -> Status {
    let name = match name_param(&mut p, "name", call) { Ok(n) => n, Err(s) => return s };
    let host = match p.str("host", migwire::NAME_MAX) { Ok(h) => h, Err(e) => return invalid(call, e) };
    let word = match instance(state, name, &mut p, call) { Ok(w) => w, Err(s) => return s };
    if let Err(s) = finish(p, call) { return s; }
    let checked = crate::migrate::check(state, &word, host, &Job::new(call, &state.unloading));
    match checked {
        Ok((volumes, network)) => answer(call, |w| {
            w.begin_object();
            w.field_bool("network", network);
            w.key("volumes");
            w.begin_list();
            for name in volumes { w.str(&name); }
            w.end_list();
            w.end_object();
        }),
        Err(why) => failed(call, &why),
    }
}

fn migrate(state: &State, mut p: Params, call: &mut Call) -> Status {
    let move_id = match p.opt_uint("move_id", 1, u64::MAX) {
        Ok(v) => v, Err(e) => return invalid(call, e),
    };
    let name = match name_param(&mut p, "name", call) {
        Ok(n) => n,
        Err(s) => return s,
    };
    let (host, cold) = match (p.str("host", migwire::NAME_MAX), p.opt_bool("cold")) {
        (Ok(h), Ok(c)) => (h, c.unwrap_or(false)),
        (Err(e), _) | (_, Err(e)) => return invalid(call, e),
    };
    let word = match instance(state, name, &mut p, call) {
        Ok(v) => v,
        Err(s) => return s,
    };
    if let Err(s) = finish(p, call) {
        return s;
    }
    let moved = {
        let mut job = Job::new(call, &state.unloading);
        crate::migrate::migrate(state, &word, host, cold, move_id, &mut job)
    };
    match moved {
        Ok(m) => answer(call, |w| {
            w.begin_object();
            w.field_str("vm", name);
            w.field_str("host", host);
            w.field_uint("rounds", u64::from(m.rounds));
            w.field_uint("paused_ms", m.paused_ms);
            w.field_uint("sent_bytes", m.sent_bytes);
            w.field_uint("flows", m.flows as u64);
            w.end_object();
        }),
        Err(e) => failed(call, &e),
    }
}

/// `image`: an image of NBS's named `name` made of `from` -- a cloud's
/// image, qcow2 or raw, by its http(s):// URL, downloaded first, or a file
/// of nos's by its path -- as `hv image` makes one: a volume of its disk's
/// size, the image poured onto it, frozen; what fails leaves nothing. VMs
/// are made of clones of it (`create`'s `image`).
fn image(state: &State, mut p: Params, call: &mut Call) -> Status {
    let group = match p.opt_str("group_id", 32) { Ok(g) => g, Err(e) => return invalid(call, e) };
    let (name, from) = match (p.str("name", IMAGE_MAX), p.str("from", URL_MAX)) {
        (Ok(n), Ok(f)) => (n, f),
        (Err(e), _) | (_, Err(e)) => return invalid(call, e),
    };
    if let Err(s) = finish(p, call) {
        return s;
    }
    let name = name.strip_prefix("nbs:").unwrap_or(name);
    if !nbsmeta::valid_volume(name) {
        return refuse(call, Status::Invalid, VOLUME_NAME, Some("name"));
    }
    if !cloud::is_url(from) && !from.starts_with('/') {
        return refuse(call, Status::Invalid, "is an http:// or https:// URL, or a file of nos's by its path",
                      Some("from"));
    }
    let made = {
        let mut job = Job::new(call, &state.unloading);
        crate::image::make_image(&state.vms_root, &state.vms, name, from, group, &mut job)
    };
    match made {
        Ok((size, id)) => answer(call, |w| {
            w.begin_object();
            w.field_str("image", name);
            w.field_uint("volume", u64::from(id));
            w.field_uint("size_bytes", size);
            w.end_object();
        }),
        Err(e) => failed(call, &e),
    }
}

/// `forwards`: nos's ports relayed to the guest's, each `"<nos's>:<the
/// guest's>"` as vm.toml's `forward` has them.
fn forwards_param(p: &mut Params, call: &mut Call) -> Result<Vec<(u16, u16)>, Status> {
    let items = p.list("forwards", forward::MAX_FORWARDS).map_err(|e| invalid(call, e))?;
    let mut forwards = Vec::new();
    if forwards.try_reserve_exact(items.len()).is_err() {
        return Err(refuse(call, Status::Busy, "out of memory", None));
    }
    for item in items {
        let pair = item.as_str().and_then(config::forward);
        match pair {
            Some(pair) if !forwards.iter().any(|&(host, _)| host == pair.0) => forwards.push(pair),
            _ => return Err(refuse(call, Status::Invalid, "is a list of \"<nos's port>:<the guest's>\", each 1..65535 \
                                                          and each of nos's ports once", Some("forwards"))),
        }
    }
    Ok(forwards)
}

fn clone(state: &State, mut p: Params, call: &mut Call) -> Status {
    let (from, to) = match (name_param(&mut p, "name", call), name_param(&mut p, "to", call)) {
        (Ok(a), Ok(b)) => (a, b),
        (Err(s), _) | (_, Err(s)) => return s,
    };
    let port = match p.opt_uint("port", 0, net::MAX_PORTS as u64 - 1) {
        Ok(port) => port.map(|n| n as u32),
        Err(e) => return invalid(call, e),
    };
    if let Err(s) = finish(p, call) {
        return s;
    }
    if let Err(s) = folder(state, from, call) {
        return s;
    }
    if state.vms.status_of(from).is_some() {
        return refuse(call, Status::Conflict, &alloc::format!("{} is on the list -- stop it first", from),
                      Some("name"));
    }
    if store::folder_of(&state.vms_root, to).is_ok() {
        return refuse(call, Status::Conflict, &alloc::format!("{} is there already", to), Some("to"));
    }
    let cloned = {
        let mut job = Job::new(call, &state.unloading);
        crate::clone::clone(&state.vms_root, &state.vms, from, to, port, false, &mut job)
    };
    match cloned {
        Ok(c) => answer(call, |w| {
            w.begin_object();
            w.field_str("name", to);
            w.field_str("file", &c.file);
            w.key("port");
            match c.port {
                Some(p) => w.uint(u64::from(p)),
                None => w.null(),
            }
            w.field_bool("seed", c.seed);
            w.key("copied");
            w.begin_list();
            for (path, size, written) in &c.copied {
                w.begin_object();
                w.field_str("path", path);
                w.field_uint("size_bytes", *size);
                w.field_uint("written_bytes", *written);
                w.end_object();
            }
            w.end_list();
            w.end_object();
        }),
        Err(e) => failed(call, &e),
    }
}

fn delete(state: &State, mut p: Params, call: &mut Call) -> Status {
    let name = match name_param(&mut p, "name", call) {
        Ok(n) => n,
        Err(s) => return s,
    };
    let (keep, force) = match (p.opt_bool("keep_disks"), p.opt_bool("force")) {
        (Ok(k), Ok(f)) => (k.unwrap_or(false), f.unwrap_or(false)),
        (Err(e), _) | (_, Err(e)) => return invalid(call, e),
    };
    let expected = match identity(state, name, &mut p, call) {
        Ok(v) => v,
        Err(s) => return s,
    };
    if let Err(s) = finish(p, call) {
        return s;
    }
    if let Err(s) = folder(state, name, call) {
        return s;
    }
    if let Err(s) = guarded(state, name, force, call) {
        return s;
    }
    if state.vms.status_of(name).is_some() {
        return refuse(call, Status::Conflict, &alloc::format!("{} is on the list -- stop it first", name),
                      Some("name"));
    }
    let deleted = {
        let mut job = Job::new(call, &state.unloading);
        let d = store::delete(&state.vms_root, &state.vms, name, keep, force, expected);
        if let Ok(d) = &d {
            let _ = writeln!(job, "{} deleted -- {} files and folders taken away", name, d.removed);
            if let Some(Err(why)) = &d.port {
                let _ = writeln!(job, "its port of vnet's left -- {}: `vnet port delete` it", why);
            }
        }
        d
    };
    match deleted {
        Ok(d) => answer(call, |w| {
            w.begin_object();
            if let Some(volume) = &d.removed_volume { w.field_str("removed_volume", volume); }
            w.field_uint("removed", d.removed as u64);
            w.key("kept");
            w.begin_list();
            for k in &d.kept {
                w.str(k);
            }
            w.end_list();
            w.key("devices");
            w.begin_list();
            for k in &d.devices {
                w.str(k);
            }
            w.end_list();
            w.end_object();
        }),
        Err(e) => failed(call, &e),
    }
}
