//! Transfer a sealed VM definition and its optional read-only cloud seed
//! directly between the two recorded members. Never expose the seed over
//! the management API or put its contents into the Raft log.
use super::*;
use kcore::{fs, ipc::{self, Mailbox, Message}, time::Duration};

pub const FETCH: u32 = 0x7342_0001;
const DATA: u32 = 0x7342_0002;
const REFUSED: u32 = 0x7342_0003;
const MAX_SEED: usize = 256 * 1024;

pub(super) fn seed(path: &str) -> Result<Vec<u8>, String> {
    fs::read(path, MAX_SEED).map_err(|e| format!("cannot read cloud seed: {}", e))
}

fn checked(db: &Database, name: &str, owner: &str, peer: &str, revision: u64) -> Result<Value, String> {
    let v = record(db, "resources/vm", name)?.ok_or("missing placement")?;
    let decision = db.get(&format!("desired/{}", name))?.ok_or("missing decision")?;
    if num(&decision, "modified")? != revision || text(&v,"host")? != owner ||
        text(&v,"standby")? != peer || !db.registry.contains(owner, num(&v,"node")?) ||
        !db.registry.contains(peer, num(&v,"standby_id")?) || text(&v,"restart")? != "anywhere" ||
        text(&v,"cluster")? != codec::hex(&db.registry.id) ||
        v.get("prepare").and_then(Value::as_bool) != Some(true) ||
        !matches!(text(&decision, "value")?, "running" | "stopped") {
        return Err(String::from("stale or foreign standby assignment"));
    }
    Ok(v)
}

fn files(state: &State, m: &Message) -> Result<Vec<u8>, String> {
    let mut r = codec::Reader::new(&m.data);
    let name = r.str(store::NAME_MAX).filter(|s| store::valid_name(s)).ok_or("invalid name")?;
    let group = r.str(32).ok_or("invalid group")?;
    let revision = r.u64().ok_or("missing revision")?;
    if r.remaining() != 0 { return Err(String::from("invalid request")); }
    let peer = ipc::peer_name(m.from).ok_or("missing peer")?;
    let db = Database::open("control", group)?;
    let _hold = state.vms.reserve(name, "exported")?;
    let doc = checked(&db, name, &db.registry.name, &peer, revision)?;
    let folder = store::folder_of(&state.vms_root, name)?;
    let (raw, cfg) = store::load_text(&folder)?;
    if !raw.starts_with(&format!("{}{}\n", store::MANAGED, group)) ||
        store::fingerprint(&raw) != text(&doc,"config_sha256")? ||
        config::uuid_text(&cfg.options.uuid.ok_or("no UUID")?) != text(&doc,"uuid")? {
        return Err(String::from("source binding changed"));
    }
    let mut out = codec::Writer::new();
    out.u32(raw.len() as u32);
    out.fixed(raw.as_bytes());
    if let Some(hash) = doc.get("seed_sha256").and_then(Value::as_str) {
        let path = store::join(&folder.path, crate::cloud::SEED).ok_or("no seed path")?;
        if !cfg.options.disks.last().is_some_and(|(file,ro)| *ro && file == crate::cloud::SEED) {
            return Err(String::from("seed not attached"));
        }
        let bytes = seed(&path)?;
        if store::file_version(&bytes) != hash { return Err(String::from("seed changed")); }
        out.fixed(&bytes);
    }
    Ok(out.buf)
}

pub fn serve(state: &State, mb: &Mailbox, m: &Message) {
    let (tag, data) = match files(state, m) {
        Ok(v) => (DATA, v),
        Err(_) => (REFUSED, Vec::new()),
    };
    if mb.send(m.from, tag, m.reference, &data).is_err() {
        kcore::flog_limited!(crate::HV, "standby transfer reply lost");
    }
}

fn save(path: &str, bytes: &[u8]) -> Result<(), String> {
    // A previous attempt can have created this exact file. Never replace
    // an unrelated file, including after a lost reply.
    if fs::size(path).is_err() {
        fs::create(path, bytes).map_err(|e| format!("standby file creation: {}", e))?;
    }
    if fs::read(path, bytes.len()).map_err(|_| "standby file not readable")? != bytes {
        return Err(String::from("different file on standby"));
    }
    Ok(())
}

pub fn prepare(state: &State, name: &str, group: &str, uuid: [u8; 16], revision: u64) -> Result<u32, String> {
    if let Some(why) = store::name_refused(name) { return Err(why); }
    let db = Database::open("control", group)?;
    let row = record(&db, "resources/vm", name)?.ok_or("missing placement")?;
    let from = text(&row,"host")?;
    let doc = checked(&db, name, from, &db.registry.name, revision)?;
    if config::uuid_text(&uuid) != text(&doc, "uuid")? { return Err(String::from("different VM")); }
    let _hold = state.vms.reserve(name, "staged")?;
    let path = store::join(&state.vms_root, name).ok_or("no folder path")?;
    let folder = Folder { name: String::from(name), path };
    let mb = Mailbox::new(ipc::Limits { messages: 4, bytes: 512 * 1024 }).map_err(|e| String::from(e.name()))?;
    let reference = mb.next_reference();
    let mut q = codec::Writer::new();
    q.str(name);
    q.str(group);
    q.u64(revision);
    mb.send_to(&format!("{}@{}", migwire::MAILBOX, from), FETCH, reference, &q.buf)
        .map_err(|e| String::from(e.name()))?;
    let reply = mb.recv(Duration::from_millis(15000)).ok_or("standby transfer timeout")?;
    if reply.tag != DATA || reply.reference != reference || ipc::peer_name(reply.from).as_deref() != Some(from) {
        return Err(String::from("standby transfer refused or wrong peer"));
    }
    let mut r = codec::Reader::new(&reply.data);
    let len = r.u32().ok_or("missing configuration")? as usize;
    let raw = core::str::from_utf8(r.bytes(len).filter(|_| len <= config::MAX_BYTES).ok_or("invalid configuration size")?)
        .map_err(|_| "invalid configuration")?;
    let data = r.bytes(r.remaining()).ok_or("invalid seed")?;
    if !raw.starts_with(&format!("{}{}\n", store::MANAGED, group)) ||
        store::fingerprint(raw) != text(&doc,"config_sha256")? {
        return Err(String::from("standby digest changed"));
    }
    let cfg = config::parse(raw).map_err(|_| "invalid standby configuration")?;
    if cfg.options.uuid != Some(uuid) || cfg.protected || cfg.options.disks.is_empty() {
        return Err(String::from("standby VM identity changed"));
    }
    let spec = store::options_checked(&folder, &cfg)?;
    if !spec.pci.is_empty() || fs::size(&spec.kernel).is_err() ||
        spec.initrd.as_ref().is_some_and(|file| fs::size(file).is_err()) {
        return Err(String::from("standby needs matching boot assets and no passthrough"));
    }
    let has_seed = doc.get("seed_sha256").is_some();
    for (i,(file,ro)) in cfg.options.disks.iter().enumerate() {
        if has_seed && i + 1 == cfg.options.disks.len() {
            if !ro || file != crate::cloud::SEED { return Err(String::from("wrong standby seed")); }
        } else if *ro || !file.starts_with("nbs:") { return Err(String::from("nonportable VM disk")); }
    }
    if data.len() > MAX_SEED || (has_seed && store::file_version(data) != text(&doc, "seed_sha256")?) ||
        (!has_seed && !data.is_empty()) {
        return Err(String::from("wrong cloud seed"));
    }
    if checked(&db, name, from, &db.registry.name, revision)? != doc { return Err(String::from("placement changed")); }
    store::make_dirs(&folder.path).map_err(|e| format!("standby folder: {}", e))?;
    let config_file = store::join(&folder.path, store::CONFIG).ok_or("no config path")?;
    if fs::size(&config_file).is_ok() {
        if fs::read(&config_file, config::MAX_BYTES).map_err(|_| "conflicting configuration")? != raw.as_bytes() {
            return Err(String::from("standby folder belongs to a different VM"));
        }
    }
    if has_seed {
        save(&store::join(&folder.path, crate::cloud::SEED).ok_or("no seed path")?, data)?;
    }
    save(&config_file, raw.as_bytes())?;
    Ok(0)
}
